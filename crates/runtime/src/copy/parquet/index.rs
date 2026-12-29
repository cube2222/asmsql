//! What a file says about each page of a column: where it is, and its smallest and largest value. With that, readers can leave out pages that a filter rules out. All of it
//! comes right before the footer, so nobody has to read it who doesn't need it. See [the format](https://github.com/apache/parquet-format/blob/master/PageIndex.md).

use super::{bounds::{Bounds, Written}, schema::Physical, thrift::Struct};
use std::cmp::Ordering;

/// How many bytes of a text are enough to tell pages apart.
const LONGEST_BOUND: usize = 64;

/// Where a page is.
pub struct PagePlace {
    /// Counted from the start of its row group.
    pub start: usize,
    /// With its header.
    pub len: usize,
    /// Which row of the row group comes first.
    pub first_row: usize,
}

/// What's in a page.
pub struct Contents<'a> {
    pub values: usize,
    pub nulls: usize,
    /// `None` if there are no values, or if nothing is known about them.
    pub bounds: Option<Bounds<'a>>,
}

/// The places of all pages of a column, whose row group starts here.
pub fn of_places(places: &[PagePlace], start: usize) -> Vec<u8> {
    let place = |place: &PagePlace| Struct::default().long(1, (start + place.start) as i64).int(2, place.len as i32).long(3, place.first_row as i64);
    Struct::default().structures(1, places.iter().map(place).collect()).finish()
}

/// What all pages of a column contain. If that isn't known for one of them, there's nothing to say about the others either.
pub fn of_contents(pages: &[Contents], physical: Physical, are_valid: bool) -> Option<Vec<u8>> {
    let mut written: Vec<[Vec<u8>; 2]> = vec![];
    // Only of pages with values.
    let mut known: Vec<(Bounds, usize)> = vec![];
    for (number, page) in pages.iter().enumerate() {
        written.push(match page.bounds {
            None if page.values > 0 => return None,
            None => [vec![], vec![]],
            Some(bounds) => {
                known.push((bounds, number));
                let Written { min, max } = bounds.written(physical, LONGEST_BOUND, are_valid);
                [min?.bytes, max?.bytes]
            }
        });
    }
    // Texts can have another order once they are cut.
    let compare = |(before, a): &(Bounds, usize), (after, b): &(Bounds, usize)| match (*before, *after) {
        (Bounds::Numbers { min, max }, Bounds::Numbers { min: next_min, max: next_max }) => [min.cmp(&next_min), max.cmp(&next_max)],
        (Bounds::Floats { min, max }, Bounds::Floats { min: next_min, max: next_max }) => [min.total_cmp(&next_min), max.total_cmp(&next_max)],
        (Bounds::Large { min, max }, Bounds::Large { min: next_min, max: next_max }) => [min.cmp(&next_min), max.cmp(&next_max)],
        _ => [0, 1].map(|side| written[*a][side].cmp(&written[*b][side])),
    };
    let is_never = |ordering: Ordering| !known.windows(2).any(|pair| compare(&pair[0], &pair[1]).contains(&ordering));
    let order = if is_never(Ordering::Greater) { 1 } else if is_never(Ordering::Less) { 2 } else { 0 };
    let sides = |side: usize| written.iter().map(|bounds| &bounds[side]).collect::<Vec<_>>();
    let index = Struct::default()
        .booleans(1, pages.iter().map(|page| page.values == 0))
        .binaries(2, &sides(0))
        .binaries(3, &sides(1))
        .int(4, order)
        .longs(5, pages.iter().map(|page| page.nulls as i64));
    Some(index.finish())
}
