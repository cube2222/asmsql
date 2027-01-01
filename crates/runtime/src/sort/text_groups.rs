//! Puts the texts of all rows of a group together, for `string_agg`. The rows are sorted by the keys of their group, and then by the order of the texts.
//!
//! Every part is sorted by one thread, which goes right on with the texts of its groups. The first and the last one can go on in other parts, so these only
//! have pieces of them, which are put together at the end:
//!
//! ```text
//! part 1        part 2     part 3
//! a a b b c c | c c c c | c c d d e | e f ...
//! ─── ─── ───   ───────   ─── ─── ─   ─
//!   a   b  └────────┴──────┴─ c   └───┴─ e
//! ```

use super::{SortOptions, Sorted, Sorting, groups::Groups, output, with_tasks};
use crate::{
    Error, Result,
    kernels::compile,
    limit::QueryMemory,
    rows::{Chunk, Results},
    schedule::{Cancel, in_parallel},
    sink::GroupKernel,
    text::Texts,
};
use backend::Kernel;
use compiler::{Bytes, KeyEnd, LeftOfGroup, Order, SortedGroups, TextGroupState, TextGroups, TextGroupsFn, text_of};

/// The code, and what's the same for all threads.
struct Joining<'a> {
    groups: Groups<'a>,
    words: usize,
    at: usize,
    separator: &'a [u8],
    measure: Kernel,
    join: Kernel,
    output: GroupKernel<'a>,
}

/// The first or the last group of some sorted rows.
struct Edge {
    /// The number of the first row, and whether it's the last group there.
    place: (usize, bool),
    /// Its first row, with the text of all rows here.
    row: Vec<i64>,
}

/// One row for each group, with its text, as rows of the result in no particular order. Their strings are in the second part. See [`with_tasks`] for `chunks`.
pub fn text_groups<'a>(shared: &Results<'a>, order: &Order, sorted: &SortedGroups, options: &SortOptions, chunks: (Vec<Chunk<'a>>, Option<&mut Vec<Chunk<'a>>>), threads: usize, cancel: &Cancel) -> Result<(Vec<Chunk<'a>>, Vec<Texts<'a>>)> {
    let (joining, large_len) = (&Joining::new(order, sorted), options.large_texts);
    let (mut rows, mut edges, mut texts) = (vec![], vec![], vec![]);
    let found = with_tasks(shared, order, options, chunks, threads, cancel, |tasks| {
        let start = || Ok((Sorting::new(order, options, shared.memory), Worker::new(shared.memory), vec![]));
        let found = in_parallel(threads.min(tasks.len()), tasks.into_iter(), cancel, start, |(sorting, worker, results), task| {
            sorting.run(task, &|_, _| true, &mut |start, sorted| {
                let Sorted::Pairs(pairs) = sorted else { unreachable!("rows with a text are too large to be moved") };
                let groups = worker.join(joining, start, pairs)?;
                if !groups.is_empty() {
                    results.push(output(shared, &joining.output, Sorted::Pairs(groups), joining.words, 0..usize::MAX)?);
                }
                Ok(())
            })
        })?;
        Ok(found.into_iter().map(|(_, worker, results)| (worker.edges, worker.texts, results)).collect::<Vec<_>>())
    })?;
    for (more_edges, more_texts, results) in found {
        edges.extend(more_edges);
        texts.push(more_texts);
        rows.extend(results);
    }
    edges.sort_by_key(|edge: &Edge| edge.place);
    let mut last = Texts::new(shared.memory);
    let (mut pairs, mut wholes, mut large) = (vec![], vec![], vec![]);
    for group in edges.chunk_by_mut(|a, b| joining.groups.same(&a.row, &b.row)) {
        pairs.extend([group[0].row[0], group[0].row.as_ptr() as i64]);
        if group.len() > 1 {
            let pieces: Vec<Bytes> = group.iter_mut().map(|edge| *unsafe { text_of(edge.row.as_mut_ptr(), joining.at) }).collect();
            wholes.push((&mut group[0].row, put_together(&pieces, joining.separator, &mut last, large_len, &mut large)?));
        }
    }
    let threads = threads.min(large.len());
    in_parallel(threads, large.into_iter(), cancel, || Ok(()), |(), (from, to)| {
        unsafe { (to as *mut u8).copy_from_nonoverlapping(from as *const u8, large_len) };
        Ok(())
    })?;
    for (row, (start, len)) in wholes {
        *unsafe { text_of(row.as_mut_ptr(), joining.at) } = Bytes::new(unsafe { std::slice::from_raw_parts(start, len) });
    }
    if !pairs.is_empty() {
        rows.push(output(shared, &joining.output, Sorted::Pairs(&pairs), joining.words, 0..usize::MAX)?);
    }
    texts.push(last);
    Ok((rows, texts))
}

/// Makes room for a single text from some neighboring pieces of it, and returns where it is, and its length. `large` gets the addresses of all parts with
/// `large_len` bytes that still have to be copied there, from and to.
fn put_together(pieces: &[Bytes], separator: &[u8], texts: &mut Texts, large_len: usize, large: &mut Vec<(usize, usize)>) -> Result<(*const u8, usize)> {
    let len = pieces.iter().map(Bytes::len).sum::<usize>() + (pieces.len() - 1) * separator.len();
    let start = texts.allocate(checked(len)?)?;
    let mut to = start;
    for (number, piece) in pieces.iter().enumerate() {
        let before = if number == 0 { &[][..] } else { separator };
        for part in before.chunks(large_len).chain(unsafe { piece.bytes() }.chunks(large_len)) {
            if part.len() == large_len { large.push((part.as_ptr().addr(), to.addr())) } else { unsafe { to.copy_from_nonoverlapping(part.as_ptr(), part.len()) } }
            to = unsafe { to.add(part.len()) };
        }
    }
    Ok((start, len))
}

/// The length of a text, unless it's too long for one.
fn checked(len: usize) -> Result<usize> {
    if u32::try_from(len).is_ok() { Ok(len) } else { Err(Error::TextTooLong) }
}

impl<'a> Joining<'a> {
    fn new(order: &'a Order, sorted: &'a SortedGroups) -> Self {
        let LeftOfGroup::Text { at, separator } = &sorted.left else { unreachable!("this is only for texts") };
        let KeyEnd { bits, texts } = sorted.group;
        let places = order.texts[..texts].iter().map(|text| text.at).collect();
        let join = TextGroups::Join { at: *at, group: sorted.group, texts: places, separator: separator.clone() };
        Joining {
            groups: Groups { order, bits, texts },
            words: order.words,
            at: *at,
            separator: separator.bytes(),
            measure: compile(|| TextGroups::Measure { at: *at }.generate()),
            join: compile(|| join.generate()),
            output: GroupKernel::new(&order.output),
        }
    }
}

/// What a thread has.
struct Worker<'a> {
    edges: Vec<Edge>,
    /// The new texts.
    texts: Texts<'a>,
    /// Pairs for the first row of each group.
    groups: Vec<i64>,
}

impl<'a> Worker<'a> {
    fn new(memory: &'a QueryMemory) -> Self {
        Worker { edges: vec![], texts: Texts::new(memory), groups: vec![] }
    }

    /// Puts the texts of some sorted rows together, given as pairs. Returns pairs for the groups that are certainly complete.
    fn join(&mut self, joining: &Joining, start: usize, pairs: &[i64]) -> Result<&[i64]> {
        let count = pairs.len() / 2;
        if count == 0 {
            return Ok(&[]);
        }
        let bytes = unsafe { joining.measure.function::<TextGroupsFn>()(pairs.as_ptr(), count, std::ptr::null_mut()) } + count * joining.separator.len();
        let strings = self.texts.allocate(checked(bytes)?)?;
        self.groups.clear();
        self.groups.reserve(pairs.len());
        let mut state = TextGroupState { output: self.groups.as_mut_ptr(), strings };
        unsafe {
            joining.join.function::<TextGroupsFn>()(pairs.as_ptr(), count, &mut state);
            self.groups.set_len(state.output.offset_from(self.groups.as_ptr()) as usize);
        }
        let last = self.groups.len() / 2 - 1;
        // The rows don't stay, but their texts do.
        for (number, is_last) in [(0, false), (last, true)].into_iter().take(1 + (last > 0) as usize) {
            let row = unsafe { std::slice::from_raw_parts(self.groups[2 * number + 1] as *const i64, joining.words) };
            self.edges.push(Edge { place: (start, is_last), row: row.to_vec() });
        }
        Ok(if last > 1 { &self.groups[2..2 * last] } else { &[] })
    }
}
