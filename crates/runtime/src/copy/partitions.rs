//! Finds out which file each row belongs to, if there's one for each combination of some values.
//!
//! The query says in which folder a row belongs, such as `a=1/b=2`. Here, each of them gets a number, which is the same for all threads.

use super::texts::Numbered;
use compiler::{Bytes, OutputColumn};
use std::{ops::Range, sync::Mutex};

/// The numbers of all folders.
#[derive(Default)]
pub struct Partitions(Mutex<Numbered>);

impl Partitions {
    pub fn folder(&self, number: usize) -> Vec<u8> {
        self.0.lock().unwrap().texts.get(number).to_vec()
    }
}

/// A thread's end of it.
pub struct PartitionReader<'a> {
    partitions: &'a Partitions,
    /// Those that this thread has seen, and which number they have for all threads.
    own: Numbered,
    numbers: Vec<u32>,
    /// The one of the last row.
    last: usize,
    /// For [`Self::clustered`]: the place that each partition has among those of the current rows.
    places: Vec<u32>,
}

/// Rows in the order of their partitions.
pub struct Clustered {
    /// Which row comes at each place. `None` if they are in this order already.
    pub order: Option<Vec<u32>>,
    /// The partitions, and which places their rows have.
    pub parts: Vec<(u32, Range<usize>)>,
}

impl<'a> PartitionReader<'a> {
    pub fn new(partitions: &'a Partitions) -> Self {
        PartitionReader { partitions, own: Numbered::default(), numbers: vec![], last: 0, places: vec![] }
    }

    /// Adds the partition of each row.
    ///
    /// # Safety
    /// There have to be strings at the addresses.
    pub unsafe fn add(&mut self, rows: &[i64], width: usize, column: &OutputColumn, to: &mut Vec<u32>) {
        let at = column.value;
        for row in rows.chunks_exact(width) {
            let folder = unsafe { (*row[at..at + 2].as_ptr().cast::<Bytes>()).bytes() };
            if self.numbers.is_empty() || self.own.texts.get(self.last) != folder {
                self.last = self.own.number(folder) as usize;
                if self.last == self.numbers.len() {
                    self.numbers.push(self.partitions.0.lock().unwrap().number(folder));
                }
            }
            to.push(self.numbers[self.last]);
        }
    }

    /// Puts rows with the same partition together. They stay in their order apart from that.
    pub fn clustered(&mut self, partitions: &[u32]) -> Clustered {
        let mut parts: Vec<(u32, Range<usize>)> = vec![];
        for partition in partitions {
            let number = *partition as usize;
            if self.places.len() <= number {
                self.places.resize(number + 1, u32::MAX);
            }
            if self.places[number] == u32::MAX {
                self.places[number] = parts.len() as u32;
                parts.push((*partition, 0..0));
            }
            parts[self.places[number] as usize].1.end += 1;
        }
        let mut start = 0;
        for (_, rows) in &mut parts {
            *rows = start..start + rows.end;
            start = rows.end;
        }
        let order = (parts.len() > 1).then(|| {
            let mut next: Vec<usize> = parts.iter().map(|(_, rows)| rows.start).collect();
            let mut order = vec![0; partitions.len()];
            for (row, partition) in partitions.iter().enumerate() {
                let next = &mut next[self.places[*partition as usize] as usize];
                order[*next] = row as u32;
                *next += 1;
            }
            order
        });
        parts.iter().for_each(|(partition, _)| self.places[*partition as usize] = u32::MAX);
        Clustered { order, parts }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_of_a_partition_come_together() {
        let partitions = Partitions::default();
        let mut reader = PartitionReader::new(&partitions);
        let mut state = 7;
        for round in 0..200 {
            let mut next = |below: u64| (random::next(&mut state) % below) as usize;
            let different = [1, 3, 1000][round % 3];
            let numbers: Vec<u32> = (0..next(500)).map(|_| 5 + next(different) as u32).collect();
            let Clustered { order, parts } = reader.clustered(&numbers);
            let order = order.unwrap_or((0..numbers.len() as u32).collect());
            let mut end = 0;
            for (number, places) in parts {
                assert!(places.start == end && !places.is_empty());
                end = places.end;
                let rows = &order[places];
                assert!(rows.is_sorted() && rows.iter().all(|row| numbers[*row as usize] == number));
                assert_eq!(numbers.iter().filter(|other| **other == number).count(), rows.len());
            }
            assert_eq!(end, numbers.len());
        }
    }
}
