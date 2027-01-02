//! What readers say about a scan, for the record of a statement. `Display` has the text for people.

use std::{fmt, time::Duration};
use unicode_width::UnicodeWidthStr;

/// A line about a scan. See [`Progress::note`](crate::Progress::note).
#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    /// What it reads.
    Read { files: Share, pieces: Option<Share>, columns: Option<Share>, bytes: u64 },
    /// What was left out of it, and what has decided that.
    Skipped(Vec<Skipped>),
    /// The same for parts of row groups.
    SkippedBytes(u64),
    /// A query for a server, and in which parts its rows come.
    Query { sql: String, by: Option<&'static str> },
    /// Anything else, in a few words.
    Other(String),
}

/// Some out of several.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Share {
    pub count: usize,
    pub of: usize,
}

impl Share {
    pub fn new(count: usize, of: usize) -> Share {
        Share { count, of }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Skipped {
    pub share: Share,
    /// Such as `row groups`.
    pub what: &'static str,
    /// Such as `Bloom filter`.
    pub by: &'static str,
}

impl fmt::Display for Share {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}/{}", grouped(self.count), grouped(self.of))
    }
}

impl fmt::Display for Detail {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Detail::Read { files, pieces, columns, bytes } => {
                match files {
                    Share { of: 1, .. } => {}
                    Share { count, of } if count == of => write!(f, "{} files, ", grouped(*of))?,
                    files => write!(f, "{files} files, ")?,
                }
                pieces.iter().try_for_each(|pieces| write!(f, "{pieces} row groups, "))?;
                columns.iter().try_for_each(|columns| write!(f, "{columns} columns, "))?;
                write!(f, "{}", megabytes(*bytes))
            }
            Detail::Skipped(parts) => {
                let mut before = "";
                for (number, Skipped { share, what, by }) in parts.iter().enumerate() {
                    f.write_str(if number == 0 { "skipped " } else { ", " })?;
                    if *what == before { write!(f, "{share} by {by}")? } else { write!(f, "{share} {what} by {by}")? }
                    before = what;
                }
                Ok(())
            }
            Detail::SkippedBytes(bytes) => write!(f, "skipped {} of pages", megabytes(*bytes)),
            Detail::Query { sql, by: None } => write!(f, "query: {sql}"),
            Detail::Query { sql, by: Some(by) } => write!(f, "query (by {by}): {sql}"),
            Detail::Other(text) => f.write_str(text),
        }
    }
}

/// Such as `1,043.5 MB`.
pub fn megabytes(bytes: u64) -> String {
    let tenths = (bytes as f64 / 1e5).round() as usize;
    format!("{}.{} MB", grouped(tenths / 10), tenths % 10)
}

/// A time in milliseconds, such as `1,046.2 ms`.
pub fn in_ms(time: Duration) -> String {
    let tenths = (time.as_secs_f64() * 10_000.0).round() as usize;
    format!("{}.{} ms", grouped(tenths / 10), tenths % 10)
}

/// A number for people, such as 1,500,000.
pub fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let is_start = |at: usize| at > 0 && (digits.len() - at) % 3 == 0;
    digits.char_indices().flat_map(|(at, digit)| is_start(at).then_some(',').into_iter().chain([digit])).collect()
}

/// Such as `1 row` and `1,500 rows`.
pub fn counted(number: usize, what: &str) -> String {
    format!("{} {what}{}", grouped(number), if number == 1 { "" } else { "s" })
}

/// How many columns of a terminal a text takes.
pub fn width_of(text: &str) -> usize {
    text.width()
}

/// The lines of a text, which are at most so wide. Only a word that's longer than that stays whole.
pub fn wrapped(text: &str, room: usize) -> Vec<String> {
    /// With less than this, every line would have a single word.
    const LEAST: usize = 20;
    let (mut lines, mut line, mut used) = (vec![], String::new(), 0);
    for word in text.split_inclusive(' ') {
        if used > 0 && used + width_of(word.trim_end()) > room.max(LEAST) {
            lines.push(std::mem::take(&mut line).trim_end().to_string());
            used = 0;
        }
        line += word;
        used += width_of(word);
    }
    lines.push(line.trim_end().to_string());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts() {
        let read = |files, pieces, columns| Detail::Read { files, pieces, columns, bytes: 1_043_460_000 }.to_string();
        assert_eq!(read(Share::new(1, 1), Some(Share::new(1, 1049)), Some(Share::new(3, 9))), "1/1,049 row groups, 3/9 columns, 1,043.5 MB");
        assert_eq!(read(Share::new(4, 4), None, None), "4 files, 1,043.5 MB");
        assert_eq!(read(Share::new(3, 4), None, None), "3/4 files, 1,043.5 MB");
        let skipped = |count, what, by| Skipped { share: Share::new(count, 4), what, by };
        let all = Detail::Skipped(vec![skipped(0, "row groups", "Bloom filter"), skipped(1, "row groups", "dictionary"), skipped(2, "rows", "page index")]);
        assert_eq!(all.to_string(), "skipped 0/4 row groups by Bloom filter, 1/4 by dictionary, 2/4 rows by page index");
        assert_eq!(wrapped("twenty columns are   enough, averylongwordwithoutspaces is not cut", 10), ["twenty columns are", "enough,", "averylongwordwithoutspaces", "is not cut"]);
        assert_eq!(wrapped("", 10), [""]);
    }
}
