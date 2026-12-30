//! Groups that also need everything in those before them. See [`RunningGroups`](compiler::RunningGroups).
//!
//! Once all groups are merged, each of them is copied to the place that its number stands for. After that, they are in order, and each one
//! is added to the next. Everything up to a group that doesn't have any before it is independent of the rest, so threads can share that.

use super::{BATCH, Collector, Shared, Table, merge_all};
use crate::{
    Result,
    schedule::{Cancel, Stop, in_parallel, run_workers},
    sink::NO_STATE,
};
use compiler::{FieldType, GroupState};
use std::ops::Range;

/// How many groups are next to each other in memory.
const PART: usize = 8 * BATCH;

/// Where the groups are.
struct Places {
    parts: Vec<*mut u8>,
    size: usize,
}

// No two threads use the same group at the same time.
unsafe impl Sync for Places {}

impl Places {
    fn at(&self, place: usize) -> *mut u8 {
        unsafe { self.parts[place / PART].add(place % PART * self.size) }
    }
}

/// Like [`merge_all`], but if the groups of the stage need those before them, they have these when `take` gets them. For `starts`, see
/// [`Input::running`](crate::Input::running).
pub(super) fn complete_all<'a, T: Send>(
    stage: &'a [Shared<'a>],
    collectors: Vec<Vec<Collector<'a>>>,
    starts: &[u32],
    (stop, cancel): (&Stop, &Cancel),
    start: impl Fn() -> Result<T> + Sync,
    take: impl Fn(&mut T, usize, &Table) -> Result<()> + Sync,
) -> Result<(Vec<T>, usize)> {
    let [shared @ Shared { running: Some((add, running)), .. }] = stage else { return merge_all(stage, collectors, stop, start, take) };
    let (layout, count) = (shared.layout(), *starts.last().expect("it has the number of groups") as usize);
    let part = |first: usize| {
        let slots = PART.min(count - first);
        let words = (slots * layout.size).div_ceil(8);
        Ok(Table { layout, memory: vec![0; words], slots, used: slots, has_own_texts: false, _reservation: shared.memory.reserve(words * 8)? })
    };
    let mut tables = (0..count).step_by(PART).map(part).collect::<Result<Vec<Table>>>()?;
    let places = &Places { parts: tables.iter_mut().map(|table| table.memory.as_mut_ptr().cast()).collect(), size: layout.size };
    let number = &layout.fields[running.number];
    let copy = |_: &mut (), _, table: &Table| {
        for group in (0..table.slots).filter(|slot| !table.is_empty(*slot)).map(|slot| table.pointer(slot)) {
            unsafe {
                let number = group.add(number.offset);
                let place = if let FieldType::Int64 = layout.fields[running.number].ty { number.cast::<u64>().read() as usize } else { number.cast::<u32>().read() as usize };
                group.copy_to_nonoverlapping(places.at(place), layout.size);
            }
        }
        Ok(())
    };
    merge_all(stage, collectors, stop, || Ok(()), copy)?;

    let add_to = |place: usize, before: usize| {
        let slots = places.at(place);
        let mut state = GroupState { slots, slots_end: unsafe { slots.add(layout.size) }, ..NO_STATE };
        unsafe { add.run(places.at(before), 1, &mut state) }
    };
    let add_up = |Range { start, end }: Range<usize>| {
        if running.descending { (start..end - 1).rev().try_for_each(|place| add_to(place, place + 1)) } else { (start + 1..end).try_for_each(|place| add_to(place, place - 1)) }
    };
    // With many short ranges, each task gets several.
    let ranges: Vec<Range<usize>> = starts.windows(2).map(|ends| ends[0] as usize..ends[1] as usize).filter(|range| !range.is_empty()).collect();
    let tasks: Vec<&[Range<usize>]> = ranges.chunk_by(|a, b| a.start / PART == b.start / PART).collect();
    let most = shared.options.threads;
    in_parallel(most.min(tasks.len()).max(1), tasks.into_iter(), cancel, || Ok(()), |(), ranges| ranges.iter().cloned().try_for_each(add_up))?;

    let (sender, ready) = crossbeam_channel::unbounded();
    tables.iter().for_each(|table| sender.send(Ok(table)).expect("the queue is open"));
    drop(sender);
    let results = run_workers(most.min(tables.len()).max(1), ready, stop, start, |target, table| take(target, 0, table))?;
    Ok((results, count))
}
