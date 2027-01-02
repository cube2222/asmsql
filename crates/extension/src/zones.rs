//! Time zones: how far local time is ahead of UTC, and when that changes.
//!
//! The system has a file for each zone, in the format of [RFC 9636](https://www.rfc-editor.org/rfc/rfc9636.html): a list of moments in UTC, each with the offset that
//! counts from then on, and at the end a rule for all later years, such as `CET-1CEST,M3.5.0,M10.5.0/3`.
//!
//! The other way around, a change at the moment `T` to the offset `o` counts from the local time `T + o` on. So if some times are skipped, as in spring, they are taken as if
//! the clock hadn't changed yet. And if some come twice, as in autumn, the second ones are meant. PostgreSQL does the same:
//!
//! ```text
//! 2024-03-31 01:00 UTC to +2 → 02:30 doesn't exist, and is before 03:00  → +1, so 01:30 UTC
//! 2024-10-27 01:00 UTC to +1 → 02:30 is there twice, and is after 02:00  → +1, so 01:30 UTC
//! ```

use crate::{Bounds, calendar::{BLOCK, DAY, HOUR, MINUTE, SECOND, civil, days, days_in}};
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

/// After this time, dates have the same weekdays again, so rules repeat.
pub const CYCLE: i64 = BLOCK * DAY;

/// One of the zones that were needed so far. They stay until the process ends.
#[derive(Clone, Copy)]
pub struct Zone(&'static Changes);

/// What's known about a zone. All times are in microseconds.
#[derive(Debug, Default)]
pub struct Changes {
    name: String,
    /// Whether the name is a rule of POSIX.
    is_rule: bool,
    /// Before all changes.
    first: i64,
    /// Moments in UTC, and the offsets from then on. In local time, they are in the same order.
    changes: Vec<(i64, i64)>,
    /// From here on, everything repeats after a [`CYCLE`], and that's how far the changes reach.
    repeats_from: Option<i64>,
}

impl PartialEq for Zone {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for Zone {}

impl Hash for Zone {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::from_ref(self.0).hash(state);
    }
}

impl fmt::Debug for Zone {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0.name)
    }
}

const FOLDER: &str = "/usr/share/zoneinfo";

/// All that were used so far.
static KNOWN: LazyLock<Mutex<HashMap<String, Zone>>> = LazyLock::new(Mutex::default);

impl Zone {
    /// By its name, such as `Europe/Warsaw`, whose letters can have any case. It can also be an offset, such as `+02:00` or `UTC+2`, where a plus is ahead of UTC.
    ///
    /// That's how DuckDB and DataFusion read offsets. In POSIX, and so in PostgreSQL and in the variable `TZ`, it's the other way around.
    pub fn named(name: &str) -> Result<Zone, String> {
        offset_of(name).map_or_else(|| Zone::find(name, false), |offset| Ok(Zone::with_offset(offset)))
    }

    /// One that's always this far ahead of UTC, in microseconds.
    fn with_offset(offset: i64) -> Zone {
        if offset == 0 {
            return Zone::utc();
        }
        let minutes = offset.abs() / MINUTE;
        let name = format!("{}{:02}:{:02}", if offset < 0 { '-' } else { '+' }, minutes / 60, minutes % 60);
        let new = |name: &String| Zone(Box::leak(Box::new(Changes { name: name.clone(), first: offset, ..Changes::default() })));
        *KNOWN.lock().unwrap().entry(name).or_insert_with_key(new)
    }

    /// By its name, or as a rule of POSIX, such as `CET-1CEST`.
    fn find(name: &str, or_rule: bool) -> Result<Zone, String> {
        let mut known = KNOWN.lock().unwrap();
        if let Some(zone) = known.get(name).filter(|zone| or_rule || !zone.0.is_rule) {
            return Ok(*zone);
        }
        let changes = match find(name) {
            Some((name, path)) => {
                let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                Changes::read(name, &bytes).ok_or_else(|| format!("{} is broken", path.display()))?
            }
            None => Some(name).filter(|_| or_rule).and_then(Changes::of_rule).ok_or_else(|| format!("there is no time zone `{name}`"))?,
        };
        // Other names of the same one are the same zone.
        let same = known.values().find(|zone| zone.0.name == changes.name).copied();
        let zone = same.unwrap_or_else(|| Zone(Box::leak(Box::new(changes))));
        known.insert(name.into(), zone);
        Ok(zone)
    }

    pub fn utc() -> Zone {
        Zone::named("UTC").or_else(|_| Zone::find("UTC0", true)).expect("it's a rule")
    }

    /// The one of the machine: from the variable `TZ`, or what the system is set to. UTC if nothing says so.
    pub fn local() -> Result<Zone, String> {
        // Some programs put a colon before a name.
        if let Some(name) = std::env::var("TZ").ok().map(|name| name.trim_start_matches(':').to_string()).filter(|name| !name.is_empty()) {
            return Zone::find(name.strip_prefix(FOLDER).map_or(&name[..], |name| name.trim_start_matches('/')), true);
        }
        // It's a link to the file. On macOS, that folder has another name.
        let link = std::fs::canonicalize("/etc/localtime").ok();
        let name = link.as_ref().and_then(|path| path.to_str()?.split_once("zoneinfo/")).map(|(_, name)| name.trim_start_matches("posix/"));
        name.map_or(Ok(Zone::utc()), Zone::named)
    }

    pub fn name(self) -> &'static str {
        &self.0.name
    }

    /// If it never changes, how far ahead of UTC it always is.
    pub fn only_offset(self) -> Option<i64> {
        self.0.changes.is_empty().then_some(self.0.first)
    }

    /// A number of microseconds, and the moment since when all offsets and all changes have been multiples of it. That's an hour or a quarter of one, if it was ever the case. Before that, many places
    /// went by their own sun.
    pub fn multiple_of_offsets(self) -> Option<(i64, i64)> {
        let Changes { first, changes, .. } = self.0;
        // The offset before all changes counts from the start.
        let all: Vec<(i64, i64)> = [(i64::MIN, *first)].into_iter().chain(changes.iter().copied()).collect();
        let is_multiple = |(start, offset): &(i64, i64), of: i64| offset % of == 0 && (*start == i64::MIN || start % of == 0);
        [HOUR, HOUR / 4].into_iter().find_map(|of| {
            let regular = all.iter().rev().take_while(|change| is_multiple(change, of)).last()?;
            // If it's not like that for most of the time that anybody has timestamps of, a smaller one is better.
            (regular.0 <= 0).then_some((of, regular.0))
        })
    }

    /// The offset before all changes, when these are, each with the offset from then on, and from which time on they repeat after each [`CYCLE`].
    pub fn changes(self, is_local: bool) -> (i64, Vec<(i64, i64)>, Option<i64>) {
        let Changes { first, changes, repeats_from, .. } = self.0;
        (*first, changes.iter().map(|change| (start(change, is_local), change.1)).collect(), *repeats_from)
    }

    /// All offsets that it ever has, each of them once.
    pub fn offsets(self) -> BTreeSet<i64> {
        self.0.changes.iter().map(|(_, offset)| *offset).chain([self.0.first]).collect()
    }

    /// How far local time is ahead of UTC, at a moment in UTC, or at a local time.
    pub fn offset(self, time: i64, is_local: bool) -> i64 {
        let time = self.0.repeated(time);
        let next = self.0.changes.partition_point(|change| start(change, is_local) <= time);
        next.checked_sub(1).map_or(self.0.first, |last| self.0.changes[last].1)
    }

    /// The offset at the first of these times, and all changes after that up to the last one. If they go on for longer than what's known, it's the changes until everything
    /// repeats, and from which time on it does, each time after [`CYCLE`].
    pub fn within(self, times: Bounds, is_local: bool) -> (i64, Vec<(i64, i64)>, Option<i64>) {
        let Changes { changes, repeats_from, .. } = self.0;
        let repeats_from = repeats_from.filter(|from| times.max >= from + CYCLE);
        // Then the first one can also be after that, and all of a cycle is needed.
        let min = repeats_from.map_or(times.min, |from| times.min.min(from));
        let first = changes.partition_point(|change| start(change, is_local) <= min);
        let last = if repeats_from.is_some() { changes.len() } else { changes.partition_point(|change| start(change, is_local) <= times.max).max(first) };
        let changes = changes[first..last].iter().map(|change| (start(change, is_local), change.1)).collect();
        (self.offset(min, is_local), changes, repeats_from)
    }

    /// The stretches with the same offset within some days around a time, as their starts and offsets. The first one also stands for everything before it.
    pub fn around(self, time: i128, is_local: bool) -> Vec<(i128, i64)> {
        /// No two offsets are further apart.
        const NEAR: i64 = 3 * DAY;
        const LIMIT: i128 = (i64::MAX - 2 * NEAR) as i128;
        let near = time.clamp(-LIMIT, LIMIT) as i64;
        let known = self.0.repeated(near);
        // Nothing changes around New Year anymore by then.
        let end = self.0.repeats_from.map_or(i64::MAX, |from| from + CYCLE - 1);
        let (first, changes, _) = self.within(Bounds::new(known - NEAR, (known + NEAR).min(end)), is_local);
        [(known - NEAR, first)].into_iter().chain(changes).map(|(start, offset)| (start as i128 + (near - known) as i128, offset)).collect()
    }
}

/// From when on a change counts, in UTC or in local time.
fn start((time, offset): &(i64, i64), is_local: bool) -> i64 {
    if is_local { time + offset } else { *time }
}

/// The file with this name, and how it's really written.
/// The offset in `+02`, `+0230`, `-5:30` or `UTC+2`, with up to 23 hours. `None` if it's something else, which can still be a name.
fn offset_of(name: &str) -> Option<i64> {
    let is_utc = name.get(..3).is_some_and(|start| ["UTC", "GMT"].iter().any(|name| start.eq_ignore_ascii_case(name)));
    let offset = &name[if is_utc { 3 } else { 0 }..];
    let (sign, digits) = offset.strip_prefix('+').map(|digits| (1, digits)).or_else(|| Some((-1, offset.strip_prefix('-')?)))?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit() || byte == b':') {
        return None;
    }
    let (hours, minutes) = digits.split_once(':').or_else(|| (digits.len() == 4).then(|| digits.split_at(2))).unwrap_or((digits, "00"));
    let number = |text: &str, most: i64| text.parse::<i64>().ok().filter(|number| *number <= most);
    let (hours, minutes) = (number(hours, 23).filter(|_| hours.len() <= 2)?, number(minutes, 59).filter(|_| minutes.len() == 2)?);
    Some(sign * (hours * HOUR + minutes * MINUTE))
}

fn find(name: &str) -> Option<(String, PathBuf)> {
    let is_usual = |char: char| char.is_ascii_alphanumeric() || "_+-/".contains(char);
    if name.is_empty() || !name.chars().all(is_usual) {
        return None;
    }
    let (mut path, mut found) = (PathBuf::from(FOLDER), vec![]);
    for part in name.split('/') {
        if !path.join(part).exists() || cfg!(target_os = "macos") {
            let entries = std::fs::read_dir(&path).ok()?.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
            let entry = entries.filter(|entry| entry.eq_ignore_ascii_case(part)).min_by_key(|entry| entry != part)?;
            found.push(entry);
        } else {
            found.push(part.to_string());
        }
        path.push(found.last().expect("it was just added"));
    }
    is_zone(&path).then(|| (found.join("/"), path))
}

/// The folder has other files as well.
fn is_zone(path: &Path) -> bool {
    path.is_file() && std::fs::read(path).is_ok_and(|bytes| bytes.starts_with(b"TZif"))
}

// ---- Files ----

/// Takes bytes from the start of the file.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn numbers<const N: usize>(&mut self, count: usize) -> Option<impl Iterator<Item = [u8; N]> + use<'a, N>> {
        Some(self.take(count.checked_mul(N)?)?.as_chunks().0.iter().copied())
    }
}

/// How many entries each part of a file has.
struct Header {
    version: u8,
    utc_marks: usize,
    standard_marks: usize,
    leap_seconds: usize,
    changes: usize,
    offsets: usize,
    names: usize,
}

fn header(reader: &mut Reader) -> Option<Header> {
    let start = reader.take(20)?;
    let mut counts = reader.numbers::<4>(6)?.map(|count| u32::from_be_bytes(count) as usize);
    let mut next = || counts.next();
    let (utc_marks, standard_marks, leap_seconds, changes, offsets, names) = (next()?, next()?, next()?, next()?, next()?, next()?);
    start.starts_with(b"TZif").then_some(Header { version: start[4], utc_marks, standard_marks, leap_seconds, changes, offsets, names })
}

impl Changes {
    fn read(name: String, bytes: &[u8]) -> Option<Changes> {
        let mut reader = Reader(bytes);
        let first = header(&mut reader)?;
        // The same follows with 64 bits. The first version doesn't have that, but is 20 years old.
        if first.version < b'2' {
            return None;
        }
        reader.take(first.changes * 5 + first.offsets * 6 + first.names + first.leap_seconds * 8 + first.standard_marks + first.utc_marks)?;
        let Header { utc_marks, standard_marks, leap_seconds, changes, offsets, names, .. } = header(&mut reader)?;
        let times: Vec<i64> = reader.numbers::<8>(changes)?.map(i64::from_be_bytes).collect();
        let kinds = reader.take(changes)?;
        let offsets: Vec<i64> = reader.numbers::<6>(offsets)?.map(|[a, b, c, d, ..]| i32::from_be_bytes([a, b, c, d]) as i64 * SECOND).collect();
        reader.take(names + leap_seconds * 12 + standard_marks + utc_marks)?;
        let rule = str::from_utf8(reader.0).ok()?.trim_matches('\n');

        // Some files start with a change at the beginning of time.
        let known = times.iter().zip(kinds).map(|(time, kind)| Some((time.checked_mul(SECOND), *offsets.get(*kind as usize)?)));
        let known: Vec<(Option<i64>, i64)> = known.collect::<Option<_>>()?;
        let started = known.iter().take_while(|(time, _)| time.is_none()).last().map(|(_, offset)| *offset);
        let changes = known.into_iter().filter_map(|(time, offset)| Some((time?, offset))).collect();
        let mut zone = Changes { name, is_rule: false, first: started.or(offsets.first().copied())?, changes, repeats_from: None };
        if !rule.is_empty() {
            zone.go_on(&Rule::parse(rule)?);
        }
        zone.remove_same();
        // Otherwise, nobody could say which offset a local time has.
        zone.changes.is_sorted_by_key(|change| start(change, true)).then_some(zone)
    }

    /// One that only has a rule.
    fn of_rule(rule: &str) -> Option<Changes> {
        let parsed = Rule::parse(rule)?;
        let mut zone = Changes { name: rule.into(), is_rule: true, first: parsed.standard, changes: vec![], repeats_from: None };
        zone.go_on(&parsed);
        zone.remove_same();
        Some(zone)
    }

    /// Adds the changes of all years after the last one, until they repeat.
    fn go_on(&mut self, rule: &Rule) {
        let last = self.changes.last().map(|(time, _)| *time);
        let Some(summer) = &rule.summer else {
            // The last change before that is usually to the same offset.
            if let Some(last) = last && self.changes.last().is_some_and(|(_, offset)| *offset != rule.standard) {
                self.changes.push((last + 1, rule.standard));
            }
            return;
        };
        // Clocks haven't been changed for longer than that.
        let year_of = |time: i64| civil(time.div_euclid(DAY)).0;
        let first = last.map_or(1900, year_of);
        // The first year may have only one of them left. After the second one, everything is by the rule.
        for year in first..first + 403 {
            let start = summer.start.moment(year) - rule.standard;
            let end = summer.end.moment(year) - summer.offset;
            let mut both = [(start, summer.offset), (end, rule.standard)];
            both.sort();
            self.changes.extend(both.into_iter().filter(|(time, _)| last.is_none_or(|last| *time > last)));
        }
        self.repeats_from = Some(days(first + 2, 1, 1) * DAY);
    }

    /// Only those that change the offset are needed. Others are about the name of the time.
    fn remove_same(&mut self) {
        let mut before = self.first;
        self.changes.retain(|(_, offset)| std::mem::replace(&mut before, *offset) != *offset);
    }

    /// The same time in the part that's known.
    fn repeated(&self, time: i64) -> i64 {
        match self.repeats_from {
            Some(from) if time >= from => from + (time - from) % CYCLE,
            _ => time,
        }
    }
}

// ---- Rules ----

/// When clocks change in every year, as in the variable `TZ` of POSIX: `CET-1CEST,M3.5.0,M10.5.0/3`.
#[derive(Debug, PartialEq)]
struct Rule {
    standard: i64,
    summer: Option<Summer>,
}

#[derive(Debug, PartialEq)]
struct Summer {
    offset: i64,
    start: Yearly,
    end: Yearly,
}

/// A local time in every year.
#[derive(Debug, PartialEq)]
struct Yearly {
    day: DayOfYear,
    /// After midnight. It can be on another day.
    time: i64,
}

#[derive(Debug, PartialEq)]
enum DayOfYear {
    /// From 1 to 365, without counting February 29th.
    WithoutLeapDay(i64),
    /// From 0 to 365.
    Any(i64),
    /// The first to fourth weekday of a month, or the last one for 5. Sunday is 0.
    Weekday { month: i64, week: i64, weekday: i64 },
}

impl Yearly {
    fn moment(&self, year: i64) -> i64 {
        let date = match self.day {
            // March 1st is always the 60th.
            DayOfYear::WithoutLeapDay(day) if day >= 60 => days(year, 3, 1) + day - 60,
            DayOfYear::WithoutLeapDay(day) => days(year, 1, 1) + day - 1,
            DayOfYear::Any(day) => days(year, 1, 1) + day,
            DayOfYear::Weekday { month, week, weekday } => {
                let first = days(year, month, 1);
                let day = first + (weekday - (first + 4)).rem_euclid(7) + (week - 1) * 7;
                if day - first >= days_in(year, month) { day - 7 } else { day }
            }
        };
        date * DAY + self.time
    }
}

impl Rule {
    fn parse(text: &str) -> Option<Rule> {
        let mut rest = text;
        name(&mut rest)?;
        let standard = -time(&mut rest)?;
        if rest.is_empty() {
            return Some(Rule { standard, summer: None });
        }
        name(&mut rest)?;
        let offset = if rest.is_empty() || rest.starts_with(',') { standard + 3600 * SECOND } else { -time(&mut rest)? };
        // Without its own days, it's as in the United States.
        let rule = if rest.is_empty() { "M3.2.0,M11.1.0" } else { rest.strip_prefix(',')? };
        let (start, end) = rule.split_once(',')?;
        Some(Rule { standard, summer: Some(Summer { offset, start: yearly(start)?, end: yearly(end)? }) })
    }
}

/// Letters, or anything in `<>`.
fn name(rest: &mut &str) -> Option<()> {
    let end = match rest.strip_prefix('<') {
        Some(name) => name.find('>')? + 2,
        None => rest.find(|char: char| !char.is_ascii_alphabetic()).unwrap_or(rest.len()),
    };
    *rest = &rest[end..];
    (end >= 3).then_some(())
}

/// `[+-]hh[:mm[:ss]]`
fn time(rest: &mut &str) -> Option<i64> {
    let sign = if rest.starts_with('-') { -1 } else { 1 };
    let text = rest.trim_start_matches(['+', '-']);
    let end = text.find(|char: char| !char.is_ascii_digit() && char != ':').unwrap_or(text.len());
    let mut parts = text[..end].split(':').map(|part| part.parse::<i64>().ok());
    let (hours, minutes, seconds) = (parts.next()??, parts.next().unwrap_or(Some(0))?, parts.next().unwrap_or(Some(0))?);
    *rest = &text[end..];
    (parts.next().is_none() && hours <= 167 && minutes < 60 && seconds < 60).then_some(sign * (hours * 3600 + minutes * 60 + seconds) * SECOND)
}

fn yearly(text: &str) -> Option<Yearly> {
    let (day, mut at) = text.split_once('/').unwrap_or((text, "2"));
    let time = time(&mut at).filter(|_| at.is_empty())?;
    let number = |text: &str, range: std::ops::RangeInclusive<i64>| text.parse().ok().filter(|number| range.contains(number));
    let day = match day.as_bytes().first()? {
        b'M' => {
            let mut parts = day[1..].split('.');
            let mut next = |range| number(parts.next()?, range);
            DayOfYear::Weekday { month: next(1..=12)?, week: next(1..=5)?, weekday: next(0..=6)? }
        }
        b'J' => DayOfYear::WithoutLeapDay(number(&day[1..], 1..=365)?),
        _ => DayOfYear::Any(number(day, 0..=365)?),
    };
    Some(Yearly { day, time })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3600 * SECOND;

    fn at(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> i64 {
        days(year, month, day) * DAY + (hour * 60 + minute) * 60 * SECOND
    }

    #[test]
    fn changes_of_a_zone() {
        let zone = Zone::named("Europe/Warsaw").unwrap();
        for (time, hours) in [
            (at(2024, 3, 31, 0, 59), 1), (at(2024, 3, 31, 1, 0), 2), (at(2024, 10, 27, 0, 59), 2), (at(2024, 10, 27, 1, 0), 1),
            // By the rule, and once everything has repeated.
            (at(2050, 3, 27, 0, 59), 1), (at(2050, 3, 27, 1, 0), 2), (at(2450, 3, 27, 0, 59), 1), (at(2450, 3, 27, 1, 0), 2), (at(200_050, 3, 27, 1, 0), 2), (at(200_050, 12, 1, 1, 0), 1),
        ] {
            assert_eq!(zone.offset(time, false), hours * HOUR, "{time}");
        }
        assert_eq!(zone.offset(at(1800, 1, 1, 0, 0), false), HOUR + 24 * 60 * SECOND);
        // 02:30 isn't there, and then it's there twice.
        for (time, hours) in [
            (at(2024, 3, 31, 1, 59), 1), (at(2024, 3, 31, 2, 30), 1), (at(2024, 3, 31, 3, 0), 2), (at(2024, 10, 27, 1, 59), 2), (at(2024, 10, 27, 2, 0), 1), (at(2024, 10, 27, 2, 30), 1),
        ] {
            assert_eq!(zone.offset(time, true), hours * HOUR, "{time}");
        }
    }

    #[test]
    fn names() {
        let warsaw = Zone::named("Europe/Warsaw").unwrap();
        assert_eq!(Zone::named("europe/WARSAW").unwrap(), warsaw);
        assert_eq!(Zone::named("europe/WARSAW").unwrap().name(), "Europe/Warsaw");
        assert_eq!(Zone::named("UTC").unwrap().only_offset(), Some(0));
        assert_eq!(Zone::utc().only_offset(), Some(0));
        assert_ne!(Zone::named("Asia/Kathmandu").unwrap(), warsaw);
        for name in ["", "nowhere", "Europe", "Europe/", "../../etc/passwd", "/etc/passwd", "Europe/../Europe/Warsaw", "zone.tab", "UTC+", "+", "2", "+24:00", "UTC+2:3", "+02:60", "+02:", "+020", "UTC+123", "UTC +2", "UT+2", "+é", "CET-1CEST,M3.5.0", "Europe/Warsaw "] {
            assert!(Zone::named(name).is_err(), "{name}");
        }
        for (names, minutes, written) in [
            (&["+02:00", "+02", "+0200", "+2", "UTC+2", "UTC+02", "UTC+02:00", "utc+2", "GMT+2", "Etc/GMT-2"][..], 120, "+02:00"), (&["-05:30", "-0530", "UTC-5:30", "gmt-05:30"], -330, "-05:30"), (&["+23:59"], 1439, "+23:59"),
            (&["+00:00", "UTC-0", "GMT+0"], 0, "UTC"),
        ] {
            for name in names {
                let zone = Zone::named(name).unwrap();
                assert_eq!(zone.only_offset(), Some(minutes * 60 * SECOND), "{name}");
                assert_eq!(zone.name(), if name.contains('/') { name } else { written });
            }
        }
        // In POSIX, a plus is west of UTC.
        assert_eq!(Zone::find("UTC+2", true).unwrap().only_offset(), Some(-120 * 60 * SECOND));
        assert_eq!(Zone::named("UTC+2").unwrap().only_offset(), Some(120 * 60 * SECOND));
    }

    #[test]
    fn rules() {
        let zone = |rule: &str| Changes::of_rule(rule).map(|changes| Zone(Box::leak(Box::new(changes))));
        // The same as the file, for a year with this rule.
        let (rule, warsaw) = (zone("CET-1CEST,M3.5.0,M10.5.0/3").unwrap(), Zone::named("Europe/Warsaw").unwrap());
        for hour in 0..24 * 366 {
            let time = at(2024, 1, 1, 0, 30) + hour * HOUR;
            assert_eq!([rule.offset(time, false), rule.offset(time, true)], [warsaw.offset(time, false), warsaw.offset(time, true)], "{hour}");
        }
        let offset = |rule: &str, time: i64| zone(rule).unwrap().offset(time, false);
        assert_eq!(offset("UTC0", 0), 0);
        assert_eq!(offset("<+0545>-5:45", 0), 5 * HOUR + 45 * 60 * SECOND);
        // Without days, it's as in the United States.
        assert_eq!([offset("EST5EDT", at(2024, 3, 10, 6, 59)), offset("EST5EDT", at(2024, 3, 10, 7, 0))], [-5 * HOUR, -4 * HOUR]);
        // Days of the year, with and without February 29th.
        assert_eq!([offset("AAA0BBB,J60/0,J61/0", at(2024, 3, 1, 0, 0)), offset("AAA0BBB,J60/0,J61/0", at(2023, 3, 1, 0, 0)), offset("AAA0BBB,59/0,60/0", at(2024, 2, 29, 0, 0))], [HOUR; 3]);
        // Before midnight, which is the day before.
        assert_eq!(offset("<-02>2<-01>,M3.5.0/-1,M10.5.0/0", at(2024, 3, 31, 1, 0)), -HOUR);
        for rule in ["", "A0", "CET", "CET-1CEST,M3.5.0,M13.5.0", "CET-1CEST,M3.5.0", "CET-1CEST,M3.5.0,M10.5.0,", "CET-1CEST,J0,J5", "CET-200", "<+05-5", "CET-1CEST,M3.5.0/x,M10.5.0"] {
            assert!(Changes::of_rule(rule).is_none(), "{rule}");
        }
    }

    /// Broken files are an error, whatever is in them.
    #[test]
    fn broken_files() {
        let bytes = std::fs::read(Path::new(FOLDER).join("Europe/Warsaw")).unwrap();
        assert!(Changes::read(String::new(), &bytes).is_some());
        for len in (0..bytes.len()).step_by(7) {
            // The rule at the end can also be cut off after its first part.
            let _ = Changes::read(String::new(), &bytes[..len]);
        }
        for at in 0..bytes.len() {
            for value in [0, 0xff, 0x80] {
                let mut bytes = bytes.clone();
                bytes[at] = value;
                let _ = Changes::read(String::new(), &bytes);
            }
        }
    }

    /// What's asked for in ranges is the same as for each time on its own.
    #[test]
    fn ranges() {
        for name in ["Europe/Warsaw", "Pacific/Apia", "Asia/Kathmandu", "Africa/Casablanca", "Asia/Manila", "America/Juneau", "Australia/Lord_Howe", "Antarctica/Troll", "UTC"] {
            let zone = Zone::named(name).unwrap();
            for (min, max) in [(at(1840, 1, 1, 0, 0), at(1950, 1, 1, 0, 0)), (at(2010, 5, 1, 0, 0), at(2012, 2, 1, 0, 0)), (at(2030, 1, 1, 0, 0), at(2100, 1, 1, 0, 0)), (at(2300, 1, 1, 0, 0), at(5000, 1, 1, 0, 0)), (at(7000, 1, 1, 0, 0), at(7001, 1, 1, 0, 0))] {
                for is_local in [false, true] {
                    let (first, changes, repeats_from) = zone.within(Bounds::new(min, max), is_local);
                    for i in 0..5000 {
                        let time = min + (max - min) / 5000 * i;
                        let known = match repeats_from {
                            Some(from) if time >= from => from + (time - from) % CYCLE,
                            _ => time,
                        };
                        let last = changes.iter().take_while(|(start, _)| *start <= known).last();
                        assert_eq!(last.map_or(first, |(_, offset)| *offset), zone.offset(time, is_local), "{name} at {time}");
                        let near = zone.around(time as i128, is_local);
                        for near_time in [time, time + 2 * DAY, time - 2 * DAY] {
                            let last = near.iter().take_while(|(start, _)| *start <= near_time as i128).last().unwrap();
                            assert_eq!(last.1, zone.offset(near_time, is_local), "{name} at {near_time}, around {time}");
                        }
                    }
                }
            }
        }
    }
}
