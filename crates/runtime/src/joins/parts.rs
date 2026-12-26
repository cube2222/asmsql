//! Finds keys by one of their parts, if that one already says what the others are. That's common for keys such as `tenant = ... AND id = ...`,
//! where the id alone would be enough. It can be found like a key that has nothing else, with a bitmap or just by its distance to the smallest
//! one. The other parts only have to be compared, which mostly saves looking for the place of a hash.
//!
//! Whether there's such a part is only known once all rows are there: rows where it's the same must have the same in all other parts. That
//! doesn't mean that all rows are different.
//!
//! It's only for keys of numbers. With a string as another part, following the addresses of all strings takes longer than it saves.

use super::{
    building::Building,
    index::{Finder, Index},
    places::Places,
    store::Chunk,
};
use crate::{Result, sink::BATCH};
use compiler::{KeyFindFn, KeyShape, KeyState, ROWS_PER_STEP};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed},
};

/// How many rows to look at before trying a part. Most of those that repeat with something else are found right there.
const SAMPLE: usize = 1024;

pub struct Part {
    /// Which of the numbers of a key it is, and how many there are. Null isn't in any key, or it has a number of its own, and floats have the
    /// numbers of their order. So keys are the same if all of their numbers are.
    at: usize,
    width: usize,
    /// Finds its values.
    find: KeyFindFn,
}

impl<'m> Index<'m> {
    /// `None` if there's no such part. `range` returns the smallest number at a place of the keys and how many there are up to the largest
    /// one, if that's not too many, and `most` is the same as for [`Index::numbered`].
    pub(super) fn by_part(building: &Building<'_, 'm>, shape: &KeyShape, range: impl Fn(usize) -> Option<(i64, usize)>, most: impl Fn(usize) -> usize) -> Result<Option<(Self, Places<'m>)>> {
        let width = shape.width;
        let mut parts = (0..width).filter(|_| shape.texts.is_empty()).filter_map(|at| Some((at, range(at)?)));
        let Some((at, (min, numbers))) = parts.find(|(at, _)| decides_in_sample(building, width, *at)) else { return Ok(None) };
        let Some((index, numbers)) = Index::numbered(building, (at, width), min, numbers, most)? else { return Ok(None) };
        let keys = index.keys;
        // Several rows can have the same key, and all of them write the same numbers then. If it turns out that they don't, nobody uses these.
        let stored = building.defaults::<i64>(keys * width)?;
        let own = |number: u32| unsafe { std::slice::from_raw_parts(stored.as_ptr().add(number as usize * width).cast::<AtomicI64>(), width) };
        let rows = |first: usize, chunk: &Chunk| unsafe { numbers.read(first..first + chunk.rows) }.iter().copied();
        building.each_chunk(|first, chunk| {
            for (number, key) in rows(first, chunk).zip(chunk.keys.chunks_exact(width)) {
                own(number).iter().zip(key).for_each(|(to, part)| to.store(*part, Relaxed));
            }
        })?;
        let is_right = AtomicBool::new(true);
        building.each_chunk(|first, chunk| {
            let is_same = |(number, key): (u32, &[i64])| own(number).iter().zip(key).all(|(stored, part)| stored.load(Relaxed) == *part);
            if is_right.load(Relaxed) && !rows(first, chunk).zip(chunk.keys.chunks_exact(width)).all(is_same) {
                is_right.store(false, Relaxed);
            }
        })?;
        if !is_right.into_inner() {
            return Ok(None);
        }
        let Finder::Numbers(find) = index.finder else { unreachable!("it's about a single number") };
        let (stored, reservation) = unsafe { stored.finish() };
        let _reservations = index._reservations.into_iter().chain([reservation]).collect();
        let index = Index { finder: Finder::Part(Part { at, width, find }), stored, _reservations, ..index };
        Ok(Some((index, Places::new(building, Some(numbers), keys)?)))
    }
}

/// Whether a few of the rows still allow that a part says what the others are.
fn decides_in_sample(building: &Building, width: usize, at: usize) -> bool {
    let mut seen: HashMap<i64, &[i64]> = HashMap::with_capacity(SAMPLE);
    let keys = building.chunks.iter().flat_map(|(_, chunk)| chunk.keys.chunks_exact(width));
    keys.take(SAMPLE).all(|key| *seen.entry(key[at]).or_insert(key) == key)
}

impl Part {
    /// See [`Index::find`]. The keys are in the state, and `stored` has all keys of the table.
    ///
    /// # Safety
    /// The state has to have room for as many keys.
    pub unsafe fn find(&self, state: &mut KeyState, keys: &[i64], count: usize, stored: &[i64], own: &mut Vec<i64>) -> usize {
        let Part { at, width, find } = *self;
        own.clear();
        // Some kernels overwrite what comes after the keys.
        own.reserve(BATCH + ROWS_PER_STEP);
        own.extend(keys[..count * width].iter().skip(at).step_by(width));
        state.keys = own.as_ptr();
        let kept = unsafe { find(state, count) } as usize;
        let key = |number: usize| unsafe { keys.get_unchecked(number * width..(number + 1) * width) };
        let stored = |number: usize| unsafe { stored.get_unchecked(number * width..(number + 1) * width) };
        // Most keys have two numbers.
        match (width, 1 - at.min(1)) {
            (2, other) => unsafe { keep(state, kept, |a, b| key(a)[other] == stored(b)[other]) },
            _ => unsafe { keep(state, kept, |a, b| key(a) == stored(b)) },
        }
    }
}

/// Only keeps the keys that are really the same. Returns how many there are.
///
/// # Safety
/// The state has to have this many keys that were found.
#[inline(always)]
unsafe fn keep(state: &mut KeyState, kept: usize, is_same: impl Fn(usize, usize) -> bool) -> usize {
    let mut count = 0;
    for i in 0..kept {
        unsafe {
            let key = *state.found.add(i);
            let number = *state.matches.add(key as usize);
            // That's never after the one that was just read, and it doesn't matter if the next one takes its place.
            *state.found.add(count) = key;
            count += is_same(key as usize, number as usize) as usize;
        }
    }
    count
}
