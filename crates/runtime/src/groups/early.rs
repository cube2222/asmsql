//! Merges partitions before all rows are there, if memory gets scarce.
//!
//! A thread that sends its rows straight to the partitions keeps each one, even if there are only a few groups in the end. That's fast, but
//! joins can have billions of rows. So if the query takes a good part of its limit, the thread merges the groups that it has in each
//! partition, one after the other, and gives back the memory of the rest. It does that again whenever its partitions have doubled since. So
//! if no two rows share a group, all of this together doesn't move more than twice as much as there is in the end. And if there are only a
//! few groups, its table can grow until it has all of them, and the partitions aren't needed anymore.

use super::{Chunk, Collector, Merger, PARTITION_BITS, PATIENCE, Part, Strategy, first_chunk};
use crate::Result;

/// If it leaves less than one of this many groups, the next rows go to the table first, which may then get large enough for all of them.
const MANY_SHARED: usize = 4;

/// But not larger than this, in bytes. The caches are smaller, and then partitions are as fast.
const LARGEST_TABLE: usize = 64 << 20;

/// Every partition always has a chunk with room for some batches. Merging can't change that, so it's only worth it if there's this many times
/// as much in the partitions.
const ENOUGH_CHUNKS: usize = 2;

/// When to do that.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MergeEarly {
    /// If the query uses more than half of the memory that it may take.
    IfNeeded,
    /// Whenever the partitions have doubled.
    Always,
    Never,
}

impl Collector<'_> {
    /// Merges the partitions if it's time for that. All groups have to be in there, and not in the table.
    pub(super) fn merge_if_needed(&mut self) -> Result<()> {
        let Collector { shared, partitions: Some(partitions), .. } = self else { return Ok(()) };
        let wants = match shared.options.groups.merge_early {
            MergeEarly::IfNeeded => shared.memory.is_scarce(),
            MergeEarly::Always => true,
            MergeEarly::Never => false,
        };
        let bytes = |partitions: &super::Partitions| (0..partitions.next.len()).map(|p| partitions.bytes(p)).sum::<usize>();
        let least = match shared.options.groups.merge_early {
            MergeEarly::Always => 0,
            _ => ENOUGH_CHUNKS * (first_chunk(shared.layout().size) << PARTITION_BITS),
        };
        if !wants || bytes(partitions) < self.merge_at.max(least) {
            return Ok(());
        }
        let before = bytes(partitions);
        self.merge_partitions()?;
        let partitions = self.partitions.as_ref().expect("it was there just now");
        let after = bytes(partitions);
        self.merge_at = (2 * after).max(self.shared.options.groups.table_size);
        self.window.start(partitions);
        if after * MANY_SHARED < before && self.shared.options.groups.strategy == Strategy::Adaptive {
            (self.direct, self.patience) = (0, PATIENCE);
            // At most half of the slots are in use, and the size is a power of two.
            self.table_size = (4 * after).clamp(self.table_size, LARGEST_TABLE.max(self.table_size));
        }
        Ok(())
    }

    fn merge_partitions(&mut self) -> Result<()> {
        let Collector { shared, partitions: Some(partitions), texts, pieces, next, .. } = self else { unreachable!("there's something to merge") };
        let (layout, mut merger) = (shared.layout(), Merger::new(shared)?);
        partitions.finish();
        // Better texts of all partitions are in here.
        let _others = texts.start_again(PARTITION_BITS);
        let mut pieces_before = Some(pieces.start_again());
        // Groups that were passed on still have theirs.
        if !next.is_empty() && let Some(before) = pieces_before.take() {
            before.leave();
        }
        for number in 0..partitions.next.len() {
            let (part, chunks) = (Part { number, bits: PARTITION_BITS }, std::mem::take(&mut partitions.chunks[number]));
            if chunks.is_empty() {
                continue;
            }
            merger.merge(part, &chunks, &[], usize::MAX)?;
            // Everything is in the table now, apart from the strings.
            drop(chunks);
            let table = &merger.table;
            let _strings = texts.start_partition_again(number);
            let bytes = table.used * layout.size;
            // With as much room for the next rows as a new partition has.
            let capacity = bytes + first_chunk(layout.size);
            let reservation = shared.memory.reserve(capacity)?;
            let mut chunk = Chunk { memory: Vec::with_capacity(capacity.div_ceil(8)), used: bytes, _reservation: reservation };
            let end = unsafe { chunk.memory.as_mut_ptr().cast::<u8>().add(capacity) };
            let mut next = chunk.memory.as_mut_ptr().cast::<u8>();
            for group in (0..table.slots).filter(|slot| !table.is_empty(*slot)).map(|slot| table.pointer(slot)) {
                unsafe {
                    group.copy_to_nonoverlapping(next, layout.size);
                    texts.keep_again(next, layout, number)?;
                    for (field, separator) in &shared.grouping.texts {
                        pieces.copy_again(next.add(layout.fields[*field].offset), separator)?;
                    }
                    next = next.add(layout.size);
                }
            }
            merger.groups = table.used << part.bits;
            partitions.chunks[number].push(chunk);
            (partitions.next[number], partitions.end[number], partitions.full[number]) = (next, end, 0);
        }
        partitions.room = 0;
        Ok(())
    }
}
