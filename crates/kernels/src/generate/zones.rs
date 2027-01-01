//! Looks up how far the local time of a zone is from UTC, if there are too many changes to compare a time with each of them.
//!
//! All times are split into stretches of the same length, and for each of these, a table has the number of changes before it. Usually, there's at most one more within a stretch,
//! which takes a single comparison. So the lookup has no branches, and doesn't depend on how many changes there are.

use super::division::divide;
use backend::{Builder, Cond, P, Val, X};
use extension::{CYCLE, Zone};
use std::{
    collections::HashMap,
    fmt,
    ops::Range,
    sync::{LazyLock, Mutex},
};

pub struct OffsetTable {
    /// In the unit of the times. After the last one, there are some that are never reached.
    changes: Vec<i64>,
    /// Before all changes, and after each of them.
    offsets: Vec<i64>,
    /// For each stretch, how many changes come before it. The first one starts with the first change.
    before: Vec<u32>,
    /// Each stretch has this many bits of a time.
    shift: u32,
    /// The most changes within a stretch.
    most: usize,
    /// From when on everything repeats, and after how long.
    repeats: Option<(i64, i64)>,
}

/// How many stretches there can be. A few zones have changes that are only days apart, and with shorter ones, all others would need far too many.
const MOST_STRETCHES: u64 = 8192;

impl OffsetTable {
    /// Given the offset before all changes, and these with the offset from then on. There's at least one.
    pub fn new(first: i64, changes: &[(i64, i64)], repeats: Option<(i64, i64)>) -> OffsetTable {
        let (start, end) = (changes[0].0, changes[changes.len() - 1].0);
        let shortest = changes.windows(2).map(|pair| pair[1].0 - pair[0].0).min().unwrap_or(1 << 40);
        // Then no two changes are within the same one.
        let mut shift = shortest.ilog2();
        // In nanoseconds, that can take all 64 bits.
        let since = |time: i64| time.wrapping_sub(start) as u64;
        while since(end) >> shift >= MOST_STRETCHES {
            shift += 1;
        }
        let stretch = |time: i64| (since(time) >> shift) as usize;
        let mut before = vec![0; stretch(end) + 2];
        changes.iter().for_each(|(time, _)| before[stretch(*time) + 1] += 1);
        let most = before.iter().copied().max().expect("there's at least one") as usize;
        let mut sum = 0;
        before.iter_mut().for_each(|count| {
            sum += *count;
            *count = sum;
        });
        // Whatever number comes, the lookup never goes further than this.
        let times = changes.iter().map(|(time, _)| *time).chain(vec![i64::MAX; most]).collect();
        let last = changes[changes.len() - 1].1;
        let offsets = [first].into_iter().chain(changes.iter().map(|(_, offset)| *offset)).chain(vec![last; most]).collect();
        OffsetTable { changes: times, offsets, before, shift, most, repeats }
    }

    pub fn offset(&self, time: i64) -> i64 {
        let time = match self.repeats {
            Some((from, cycle)) if time >= from => from + (time - from) % cycle,
            _ => time,
        };
        let count = self.changes.partition_point(|change| *change <= time);
        self.offsets[count]
    }

    /// The memory that its code reads.
    pub fn memory(&self) -> [Range<usize>; 3] {
        fn range<T>(slice: &[T]) -> Range<usize> {
            let range = slice.as_ptr_range();
            range.start as usize..range.end as usize
        }
        [range(&self.changes), range(&self.offsets), range(&self.before)]
    }

    /// The offset at a time.
    pub fn found(&self, f: &mut Builder, time: Val<X>) -> Val<X> {
        let time = self.repeats.map_or(time, |(from, cycle)| {
            let start = f.constant::<X>(from as u64);
            let distance = f.sub_x(time, start);
            let count = divide(f, distance, cycle as u64);
            let one = f.constant::<X>(cycle as u64);
            let rest = f.msub_x(count, one, distance);
            let earlier = f.add_x(rest, start);
            f.select_x(time, Cond::Ge, start, earlier, time)
        });
        let start = f.constant::<X>(self.changes[0] as u64);
        let since = f.select_x(time, Cond::Lt, start, start, time);
        let since = f.sub_x(since, start);
        let stretch = f.lsr_x(since, self.shift as usize);
        // The bounds that a file claims must not decide which memory we read.
        let last = f.constant::<X>(self.before.len() as u64 - 1);
        let stretch = f.select_x(stretch, Cond::BelowEq, last, stretch, last);
        let before = f.constant::<P>(self.before.as_ptr() as u64);
        let mut count = f.ldr_w_at(before, stretch);
        let changes = f.constant::<P>(self.changes.as_ptr() as u64);
        for _ in 0..self.most {
            let next = f.ldr_x_at(changes, count);
            let is_over = f.compare_x(time, Cond::Ge, next);
            count = f.add_x(count, is_over);
        }
        let offsets = f.constant::<P>(self.offsets.as_ptr() as u64);
        f.ldr_x_at(offsets, count)
    }
}

impl fmt::Debug for OffsetTable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "a zone with {} changes", self.changes.len() - self.most)
    }
}

/// The offsets of a zone at any moment in UTC, or at any local time, for kernels. Only for zones whose offset changes. They stay until the process ends.
pub fn offsets_of(zone: Zone, is_local: bool) -> &'static OffsetTable {
    static KNOWN: LazyLock<Mutex<HashMap<(Zone, bool), &'static OffsetTable>>> = LazyLock::new(Mutex::default);
    KNOWN.lock().unwrap().entry((zone, is_local)).or_insert_with(|| {
        let (first, changes, repeats_from) = zone.changes(is_local);
        Box::leak(Box::new(OffsetTable::new(first, &changes, repeats_from.map(|from| (from, CYCLE)))))
    })
}

/// The memory that these kernels read.
pub fn memory_of(zone: Zone) -> Vec<Range<usize>> {
    if zone.only_offset().is_some() { vec![] } else { [false, true].iter().flat_map(|is_local| offsets_of(zone, *is_local).memory()).collect() }
}
