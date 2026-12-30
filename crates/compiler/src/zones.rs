//! Functions of times that depend on a time zone, see [`Zone`].

use crate::{Bounds, Exact, OffsetTable, Zone, calendar::SECOND};
use extension::CYCLE;
use std::{
    collections::HashMap,
    ops::Range,
    sync::{LazyLock, Mutex},
};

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

/// Something about a time that depends on a zone. Times can be in microseconds or nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ZoneFunction {
    pub zone: Zone,
    pub kind: ZoneKind,
    /// How many of its units are in a microsecond.
    pub units: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ZoneKind {
    /// From UTC to local time.
    ToLocal,
    /// The other way around.
    ToUtc,
    /// How far local time is ahead of UTC at a moment.
    Offset,
    /// The last moment in UTC that isn't after this one, and where the local time is a multiple of this. That's never in an earlier stretch with another offset, so it's only for an
    /// hour and less.
    StartOf(i64),
}

/// Some numbers: those from the first of these on, but not from the second one on, and so on.
#[derive(Clone, Debug, PartialEq)]
pub struct Stretches(pub Vec<i128>);

impl ZoneFunction {
    pub fn is_local(self) -> bool {
        self.kind == ZoneKind::ToUtc
    }

    /// The offset that counts for a time, in its unit.
    pub fn offset(self, time: i64) -> i64 {
        self.zone.offset(time.div_euclid(self.units), self.is_local()) * self.units
    }

    pub fn apply(self, time: i64) -> i128 {
        self.with_offset(time as i128, self.offset(time) as i128)
    }

    fn with_offset(self, time: i128, offset: i128) -> i128 {
        match self.kind {
            ZoneKind::ToLocal => time + offset,
            ZoneKind::ToUtc => time - offset,
            ZoneKind::Offset => offset,
            ZoneKind::StartOf(unit) => time - (time + offset).rem_euclid(unit as i128),
        }
    }

    /// See [`Zone::within`], but in the unit of the times.
    pub fn changes(self, times: Bounds) -> (i64, Vec<(i64, i64)>, Option<(i64, i64)>) {
        let times = Bounds::new(times.min.div_euclid(self.units), times.max.div_euclid(self.units));
        let (first, changes, repeats_from) = self.zone.within(times, self.is_local());
        let changes = changes.into_iter().map(|(time, offset)| (time * self.units, offset * self.units)).collect();
        (first * self.units, changes, repeats_from.map(|from| (from * self.units, CYCLE * self.units)))
    }

    /// The smallest and the largest result for these times.
    pub fn bounds(self, times: Bounds) -> Exact {
        let (min, max) = (times.min as i128, times.max as i128);
        let (first, changes, repeats) = self.changes(times);
        let offsets = [first].into_iter().chain(changes.iter().map(|(_, offset)| *offset)).map(i128::from);
        if repeats.is_some() {
            let results = offsets.flat_map(|offset| [self.with_offset(min, offset), self.with_offset(max, offset)]);
            return results.fold(Exact { min: i128::MAX, max: i128::MIN }, |all, result| Exact { min: all.min.min(result), max: all.max.max(result) });
        }
        // Within each stretch, a later time never has a smaller result.
        let starts = [min].into_iter().chain(changes.iter().map(|(time, _)| *time as i128));
        let ends = changes.iter().map(|(time, _)| *time as i128 - 1).chain([max]);
        let results = starts.zip(ends).zip(offsets).flat_map(|((start, end), offset)| [self.with_offset(start, offset), self.with_offset(end, offset)]);
        results.fold(Exact { min: i128::MAX, max: i128::MIN }, |all, result| Exact { min: all.min.min(result), max: all.max.max(result) })
    }

    /// All times whose result is at least this. Not for offsets.
    ///
    /// Usually, these are all from some time on. But close to a change, local times can come twice, and then it can also be some before the change, and others after it.
    pub fn reaching(self, least: i128) -> Stretches {
        let units = self.units as i128;
        let around = self.zone.around(least.div_euclid(units), self.is_local());
        let starts = around.iter().map(|(start, _)| start * units);
        let mut bounds: Vec<i128> = vec![];
        for (number, ((_, offset), start)) in around.iter().zip(starts.clone()).enumerate() {
            let offset = (offset * self.units) as i128;
            let first = match self.kind {
                ZoneKind::ToLocal => least - offset,
                ZoneKind::ToUtc => least + offset,
                ZoneKind::StartOf(unit) => -(-(least + offset)).div_euclid(unit as i128) * unit as i128 - offset,
                ZoneKind::Offset => unreachable!("offsets don't grow with the time"),
            };
            // Nothing before the first one is close enough.
            let first = if number == 0 { first } else { first.max(start) };
            let end = starts.clone().nth(number + 1);
            if end.is_some_and(|end| first >= end) {
                continue;
            }
            if bounds.last() == Some(&first) { _ = bounds.pop() } else { bounds.push(first) }
            bounds.extend(end);
        }
        Stretches(bounds)
    }
}

impl Stretches {
    /// Those that only one of the two has.
    pub fn without(&self, other: &Stretches) -> Stretches {
        let mut all = [&self.0[..], &other.0].concat();
        all.sort();
        // Where both have the same, nothing changes.
        Stretches(all.chunk_by(|a, b| a == b).filter(|same| same.len() % 2 == 1).map(|same| same[0]).collect())
    }

    pub fn contains(&self, number: i128) -> bool {
        self.0.partition_point(|bound| *bound <= number) % 2 == 1
    }
}

/// `+02`, or `-04:56:02` for the times before clocks went by zones.
pub fn printed_offset(offset: i64) -> String {
    let (sign, seconds) = (if offset < 0 { '-' } else { '+' }, offset.unsigned_abs() / SECOND as u64);
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (minutes, seconds) {
        (0, 0) => format!("{sign}{hours:02}"),
        (_, 0) => format!("{sign}{hours:02}:{minutes:02}"),
        _ => format!("{sign}{hours:02}:{minutes:02}:{seconds:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{DAY, HOUR, MINUTE, days};

    /// For times around changes, what's said about ranges is the same as for each of them.
    #[test]
    fn functions_around_changes() {
        let at = |year: i64| days(year, 1, 1) * DAY;
        for name in ["Europe/Warsaw", "Pacific/Apia", "Asia/Manila", "Australia/Lord_Howe", "America/New_York", "Antarctica/Troll", "Asia/Kathmandu"] {
            let zone = Zone::named(name).unwrap();
            // The last one goes by the rule, and is after everything has repeated.
            let (_, changes, repeats_from) = zone.changes(false);
            let later = repeats_from.map(|from| from + CYCLE + 100 * DAY).into_iter().chain([0]);
            let changes: Vec<i64> = changes.iter().map(|(time, _)| *time).filter(|time| *time > at(1970) && *time < at(2030) || *time < at(1905)).chain(later).collect();
            for (change, units) in changes.iter().flat_map(|change| [(change, 1), (change, 1000)]) {
                if units == 1000 && i64::try_from(*change as i128 * 1000).is_err() {
                    continue;
                }
                for kind in [ZoneKind::ToLocal, ZoneKind::ToUtc, ZoneKind::StartOf(HOUR * units), ZoneKind::StartOf(15 * MINUTE * units)] {
                    let function = ZoneFunction { zone, kind, units };
                    let times: Vec<i64> = (-200..200).map(|i| (change + i * 17 * MINUTE + i % 3) * units).collect();
                    let results: Vec<i128> = times.iter().map(|time| function.apply(*time)).collect();
                    let bounds = function.bounds(Bounds::new(times[0], times[times.len() - 1]));
                    assert!(results.iter().all(|result| (bounds.min..=bounds.max).contains(result)), "{function:?} around {change}");
                    for least in results.iter().step_by(7).flat_map(|result| [*result, result + 1, result - 1]) {
                        let reaching = function.reaching(least);
                        let same = reaching.without(&function.reaching(least + 1));
                        for (time, result) in times.iter().zip(&results) {
                            assert_eq!([reaching.contains(*time as i128), same.contains(*time as i128)], [*result >= least, *result == least], "{function:?} of {time} is {result}, compared with {least}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn printing() {
        for (seconds, text) in [(0, "+00"), (7200, "+02"), (-3600 * 4, "-04"), (20_700, "+05:45"), (-17_762, "-04:56:02"), (45, "+00:00:45")] {
            assert_eq!(printed_offset(seconds * SECOND), text);
        }
    }
}
