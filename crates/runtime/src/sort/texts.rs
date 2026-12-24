//! Sorting if some keys are strings. Pairs are sorted by the first words of their rows. Where these are the same, their
//! words are replaced by what comes next in the key: another word of the row, or 7 bytes of a string, starting with the
//! first one that isn't the same in all of them.

use super::{Known, NO_SORT_STATE, SOME_ROWS, in_parallel, part::Sorting};
use crate::{Result, kernels::sorter, schedule::Cancel};
use compiler::{Order, Place, SortState, Sorter};
use std::{cmp::Ordering, ops::Range};

/// Pairs with the same key so far, that have to be sorted from this place on.
struct Group {
    pairs: Range<usize>,
    place: Place,
}

/// Up to this many strings are compared as a whole, instead of looking at a few more bytes of all of them.
const FEW_TEXTS: usize = 12;

impl Sorting<'_> {
    /// Sorts pairs of the first word and a pointer to the row.
    pub fn sort_texts(&mut self, pairs: &mut [i64], other: &mut [i64]) {
        // Not recursive, because strings can have a bit more in common again and again.
        let mut groups = vec![];
        self.sort_group(pairs, other, Group { pairs: 0..pairs.len(), place: Place::Word(0) }, &mut groups);
        while let Some(mut group) = groups.pop() {
            self.load(&mut pairs[group.pairs.clone()], &mut group.place);
            self.sort_group(pairs, other, group, &mut groups);
        }
    }

    /// The same rows in order.
    pub fn sorted<'r>(&mut self, rows: &[&'r [i64]]) -> Vec<&'r [i64]> {
        let mut pairs: Vec<i64> = rows.iter().flat_map(|row| [row[0], row.as_ptr() as i64]).collect();
        self.sort_texts(&mut pairs, &mut vec![0; 2 * rows.len()]);
        pairs.chunks_exact(2).map(|pair| unsafe { std::slice::from_raw_parts(pair[1] as *const i64, self.order.words) }).collect()
    }

    /// Replaces the words of pairs by those at a place in the key. If that's in a string, it moves on to where not all of
    /// them are the same.
    fn load(&self, pairs: &mut [i64], place: &mut Place) {
        match place {
            Place::Word(word) => pairs.chunks_exact_mut(2).for_each(|pair| pair[0] = unsafe { *(pair[1] as *const i64).add(*word) }),
            Place::Text { number, depth } => {
                let mut state = self.text_state(*number, *depth);
                *depth = self.call(sorter(Sorter::LoadTexts), pairs, &mut state) as usize;
            }
        }
    }

    fn text_state(&self, number: usize, depth: usize) -> SortState {
        let text = &self.order.texts[number];
        SortState { text: text.at as u64 * 8, depth: depth as u64, flip: if text.descending { u64::MAX } else { 0 }, ..NO_SORT_STATE }
    }

    /// Sorts pairs by their words, and adds those with the same ones to the groups, unless that's the end of the key.
    fn sort_group(&mut self, all: &mut [i64], other: &mut [i64], Group { pairs, place }: Group, groups: &mut Vec<Group>) {
        let start = pairs.start;
        let (pairs, other) = (&mut all[pairs.clone()], &mut other[pairs]);
        let ignored = if let Place::Word(word) = place { self.order.mask(word).trailing_zeros() } else { 0 };
        self.key_bits = 64 - ignored as usize;
        let in_place = pairs.as_ptr();
        if self.sort(pairs, other, 0).as_ptr() != in_place {
            pairs.copy_from_slice(other);
        }

        let [count_different, count_same] = [Sorter::CountDifferent { words: 2 }, Sorter::CountSame { words: 2 }].map(sorter);
        let mut first = 0;
        while first < pairs.len() {
            let mut state = SortState { shifts: [ignored as u64, 0], output: pairs[first..].as_mut_ptr().cast(), ..NO_SORT_STATE };
            first += 2 * self.call(count_different, &pairs[first..], &mut state) as usize;
            if first == pairs.len() {
                break;
            }
            state.output = pairs[first..].as_mut_ptr().cast();
            let end = first + 2 * self.call(count_same, &pairs[first..], &mut state) as usize;
            if let Some(place) = self.next(place, pairs[first] as u64)
                && !self.sort_few(&mut pairs[first..end], place)
            {
                groups.push(Group { pairs: start + first..start + end, place });
            }
            first = end;
        }
    }

    /// Where to go on with rows that have this word at a place.
    fn next(&self, place: Place, word: u64) -> Option<Place> {
        if let Place::Text { number, depth } = place {
            let is_reversed = self.order.texts[number].descending;
            // See `string_word`.
            if if is_reversed { !word } else { word } & 0xff == 8 {
                return Some(Place::Text { number, depth: depth + 7 });
            }
        }
        self.order.after(place)
    }

    /// Sorts pairs by the rest of the key if that's only a string, and if there are just a few of them.
    fn sort_few(&self, pairs: &mut [i64], place: Place) -> bool {
        let Place::Text { number, depth } = place else { return false };
        if pairs.len() > 2 * FEW_TEXTS || self.order.after(place).is_some() {
            return false;
        }
        let descending = self.order.texts[number].descending;
        let mut state = SortState { output: pairs.as_mut_ptr().cast(), ..self.text_state(number, depth) };
        self.call(sorter(Sorter::InsertTexts { descending }), pairs, &mut state);
        true
    }
}

/// If all keys of a piece come before those of the next one, so that they can be sorted on their own, this is what's known
/// about each of them.
pub fn if_apart(pieces: &[&mut [i64]], order: &Order, threads: usize, cancel: &Cancel) -> Result<Option<Vec<Known>>> {
    let compare = |a: &[i64], b: &[i64]| unsafe { order.compare(a, b) };
    let are_apart = |ranges: &[(&[i64], &[i64])]| ranges.windows(2).all(|pair| compare(pair[0].1, pair[1].0).is_le());
    // For most tables, some of the rows are enough to see that they overlap.
    let some_rows = pieces.iter().map(|piece| {
        let last = piece.len() / order.words - 1;
        ends(order, (0..=SOME_ROWS).map(|i| &piece[last * i / SOME_ROWS * order.words..][..order.words]))
    });
    if !are_apart(&some_rows.collect::<Vec<_>>()) {
        return Ok(None);
    }
    let known = in_parallel(threads, pieces.iter().enumerate(), cancel, || Ok(vec![]), |known, (number, piece)| {
        let rows = || piece.chunks_exact(order.words);
        let is_sorted = |wrong: Ordering| rows().zip(rows().skip(1)).all(|(a, b)| compare(a, b) != wrong);
        let (first, last) = (&piece[..order.words], &piece[piece.len() - order.words..]);
        known.push((number, if is_sorted(Ordering::Greater) {
            (Known::Sorted, (first, last))
        } else if is_sorted(Ordering::Less) {
            (Known::Reversed, (last, first))
        } else {
            (Known::Nothing, ends(order, rows()))
        }));
        Ok(())
    })?;
    let mut known = known.concat();
    known.sort_unstable_by_key(|(number, _)| *number);
    let (known, ranges): (Vec<Known>, Vec<_>) = known.into_iter().map(|(_, piece)| piece).unzip();
    Ok(are_apart(&ranges).then_some(known))
}

/// The first and the last of some rows in the right order.
fn ends<'r>(order: &Order, mut rows: impl Iterator<Item = &'r [i64]>) -> (&'r [i64], &'r [i64]) {
    let first = rows.next().expect("pieces aren't empty");
    rows.fold((first, first), |(least, largest), row| {
        let [is_smaller, is_larger] = [(row, least), (largest, row)].map(|(a, b)| unsafe { order.compare(a, b) }.is_lt());
        (if is_smaller { row } else { least }, if is_larger { row } else { largest })
    })
}
