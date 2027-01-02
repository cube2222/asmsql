//! Finds out where the pages of a column are, if the file has no index that says so: each header says how long its page is, so the next one comes right after that.
//!
//! ```text
//! | header | page … | header | page … | header | page … |
//!   ↓ 8 KB            ↓ 8 KB            ↓ 8 KB             until the last row that's needed
//! ```
//!
//! For a local file, that's faster than reading everything if most pages aren't needed and they are large enough. Somewhere else, each of these small reads would take as long as a large one.

use super::metadata::PageHeader;
use extension::{Storage, catch};
use std::ops::Range;

/// How much to read at once. Most headers only have 20 to 100 bytes, but they can also have the smallest and largest text of their page.
const AT_ONCE: u64 = 8 << 10;
const LARGEST: u64 = 1 << 20;

/// A disk can read about this much in the time that it takes to start with something else. So there have to be a few pages of that size.
const LEAST_PAGE: u64 = 64 << 10;
const LEAST_COLUMN: u64 = 4 * LEAST_PAGE;

/// Where the pages of a column are, up to the last one that's needed. All others count as a single one.
#[derive(Clone, Debug, PartialEq)]
pub struct FoundPages {
    /// With their headers.
    pub places: Vec<Range<u64>>,
    /// The first row of each page, and how many rows there are.
    pub starts: Vec<usize>,
    /// What comes before the first one, such as a dictionary.
    pub before: Range<u64>,
    /// Whether pages have codes for the entries of a dictionary.
    pub have_codes: Vec<bool>,
}

/// `None` if it's better to read all of it, or if the headers don't fit together. Then, whoever reads the pages finds out what's wrong. `rows` are those that are needed, in their order.
pub async fn find(file: &dyn Storage, column: Range<u64>, rows_of_group: usize, rows: &[Range<usize>], always: bool) -> Option<FoundPages> {
    let needed: usize = rows.iter().map(|rows| rows.len()).sum();
    let last = rows.last()?.end;
    if !always && (column.end - column.start < LEAST_COLUMN || 2 * needed > rows_of_group) {
        return None;
    }
    let mut found = FoundPages { places: vec![], starts: vec![], before: column.start..column.start, have_codes: vec![] };
    let (mut at, mut row, mut size) = (column.start, 0, AT_ONCE);
    while row < last {
        let start = at;
        let bytes = read(file, start..column.end.min(start + size)).await?;
        // Small pages can be in there as well.
        while row < last && at - start < bytes.len() as u64 {
            let Some((header, len)) = catch(|| Ok(PageHeader::parse(&bytes[(at - start) as usize..]))).ok() else { break };
            let end = at.checked_add(len).filter(|end| *end <= column.end)?;
            if header.is_data {
                found.places.push(at..end);
                found.starts.push(row);
                found.have_codes.push(header.has_codes);
                row += header.values;
            } else if found.places.is_empty() {
                found.before.end = end;
            }
            at = end;
        }
        // The first header can be longer than that.
        size = if at == start { Some(8 * size).filter(|size| *size <= LARGEST)? } else { AT_ONCE };
        let read_so_far = at - column.start;
        if !always && found.places.len() >= 4 && read_so_far / (found.places.len() as u64) < LEAST_PAGE {
            return None;
        }
    }
    if row < rows_of_group && at < column.end {
        found.places.push(at..column.end);
        found.starts.push(row);
        found.have_codes.push(false);
        row = rows_of_group;
    }
    found.starts.push(row);
    (row == rows_of_group).then_some(found)
}

async fn read(file: &dyn Storage, range: Range<u64>) -> Option<Vec<u8>> {
    if range.is_empty() {
        return None;
    }
    if let Some(bytes) = file.cached(range.clone(), 0) {
        return Some(bytes.to_vec());
    }
    let len = (range.end - range.start) as usize;
    file.read(vec![(range, vec![0; len])]).await.ok()?.pop()
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension::{BoxFuture, End};
    use std::{io, sync::Mutex};

    /// Remembers where it was read.
    struct File(Vec<u8>, Mutex<Vec<Range<u64>>>);

    impl Storage for File {
        fn name(&self) -> String {
            "pages".into()
        }

        fn read_end(&self, _: usize) -> BoxFuture<io::Result<End>> {
            unreachable!("only ranges are read")
        }

        fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
            for (range, buffer) in &mut ranges {
                buffer.copy_from_slice(&self.0[range.start as usize..range.end as usize]);
                self.1.lock().unwrap().push(range.clone());
            }
            Box::pin(async { Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect()) })
        }
    }

    /// A number as Thrift writes it.
    fn number(mut value: usize) -> Vec<u8> {
        value *= 2;
        let mut bytes = vec![];
        while value >= 128 {
            bytes.push(value as u8 | 128);
            value >>= 7;
        }
        bytes.push(value as u8);
        bytes
    }

    /// A page with so many values and bytes. Its header can be longer because of a text in there.
    fn page(kind: usize, values: usize, encoding: usize, len: usize, text: usize) -> Vec<u8> {
        // Nobody knows the field with the text, and its length always takes three bytes.
        let len_of_text = vec![text as u8 | 128, (text >> 7) as u8 | 128, (text >> 14) as u8];
        let own = [vec![0x15], number(values), vec![0x15], number(encoding), vec![0x78], len_of_text, vec![b'x'; text], vec![0]].concat();
        // The fields are the kind, both lengths, and then what belongs to the kind.
        let field = if kind == 2 { 0x4c } else { 0x2c };
        [vec![0x15], number(kind), vec![0x15], number(len), vec![0x15], number(len), vec![field], own, vec![0], vec![1; len]].concat()
    }

    fn found(file: &File, rows: &[Range<usize>], always: bool) -> Option<FoundPages> {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(find(file, 0..file.0.len() as u64, 100_000, rows, always))
    }

    #[test]
    fn only_headers_are_read() {
        // A dictionary, a page that needs it, and nine others. One header is longer than what's read at once.
        let pages: Vec<Vec<u8>> = [page(2, 50, 0, 90_000, 0), page(0, 10_000, 8, 100_000, 0)].into_iter().chain((0..9).map(|number| page(0, 10_000, 0, 100_000, if number == 2 { 20_000 } else { 0 }))).collect();
        let ends: Vec<u64> = pages.iter().scan(0, |end, page| { *end += page.len() as u64; Some(*end) }).collect();
        let file = File(pages.concat(), Mutex::default());
        let all = found(&file, &[0..10, 65_000..65_001], false).unwrap();
        assert_eq!((all.before, &all.starts[..]), (0..ends[0], &[0, 10_000, 20_000, 30_000, 40_000, 50_000, 60_000, 70_000, 100_000][..]));
        assert_eq!(all.have_codes, [true, false, false, false, false, false, false, false]);
        // Nobody needs what comes after the last row, so it's a single page.
        assert!(all.places.windows(2).all(|pair| pair[0].end == pair[1].start) && all.places[7] == (ends[7]..ends[10]), "{:?}", all.places);
        let read: u64 = file.1.lock().unwrap().iter().map(|range| range.end - range.start).sum();
        assert!(read < 9 * AT_ONCE + 8 * AT_ONCE, "{read}");

        // It isn't worth it if most rows are needed, and not for small pages.
        assert_eq!(found(&file, &[0..60_000], false), None);
        let small = File((0..100).flat_map(|_| page(0, 1000, 0, 5000, 0)).collect(), Mutex::default());
        assert_eq!(found(&small, &[99_000..99_001], false), None);
        assert_eq!(found(&small, &[99_000..99_001], true).unwrap().places.len(), 100);
        // Other pages than the row group has rows.
        let short = File((0..5).flat_map(|_| page(0, 10_000, 0, 100_000, 0)).collect(), Mutex::default());
        assert_eq!(found(&short, &[90_000..90_001], false), None);
        let long = File((0..5).flat_map(|_| page(0, 30_000, 0, 100_000, 0)).collect(), Mutex::default());
        assert_eq!(found(&long, &[99_999..100_000], false), None);
        // Something that isn't a page.
        assert_eq!(found(&File(vec![0xff; 1 << 20], Mutex::default()), &[0..1], false), None);
    }
}
