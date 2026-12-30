//! Sorts stored rows by text, such as dates that nobody has converted. Each text gets a number with the same order, see [`TextNumbers`]. From then on, everything works as if the
//! table had these in the first place, also for the rows that look for a match.

use super::store::{Chunk, Rows};
use crate::{
    Result,
    batch::{TextKernel, WorkBuffers},
    kernels::compile,
    limit::{QueryMemory, Reservation},
    schedule::{Cancel, in_parallel},
    sink::BATCH,
};
use compiler::{Bytes, ColumnType, ROWS_PER_STEP, TEXT_SLACK, TextForms, TextFunction, TextNumbers, start_of};
use std::{
    cmp::Ordering,
    slice::from_raw_parts,
    sync::{Arc, Mutex, OnceLock},
};

/// Puts numbers in place of all texts that rows can be [sorted by](Chunk::texts). They are the same ones for several orders, so that these can be compared. Also returns the memory that
/// they take. `None` if there are no texts.
pub fn number<'m>(rows: &mut [Rows], threads: usize, memory: &'m QueryMemory, cancel: &Cancel) -> Result<Option<(Arc<TextNumbers>, Reservation<'m>)>> {
    let mut chunks: Vec<&mut Chunk> = rows.iter_mut().flat_map(|rows| &mut rows.chunks).collect();
    if chunks.iter().all(|chunk| chunk.texts.iter().all(Vec::is_empty)) {
        return Ok(None);
    }
    let forms = each(chunks.iter(), threads, cancel, |chunk| {
        let mut forms = TextForms::default();
        texts_of(chunk).for_each(|text| forms.add(text));
        Ok(forms)
    })?;
    let (numbers, reservation) = match forms.into_iter().fold(TextForms::default(), TextForms::and).numbers() {
        Some(numbers) => (numbers, memory.reserve(0)?),
        None => {
            let all = different(&chunks, threads, cancel)?;
            let reservation = memory.reserve(TextNumbers::size_of_sorted(&all))?;
            (TextNumbers::sorted(&all), reservation)
        }
    };
    let numbers = Arc::new(numbers);
    let function = TextFunction::Number(numbers.clone());
    let (kernel, other) = (compile(|| function.generate()), OnceLock::new());
    let kernel = TextKernel::new(&function, &kernel, &other, memory);
    each(chunks.iter_mut(), threads, cancel, |chunk| {
        for (texts, own) in std::mem::take(&mut chunk.texts).into_iter().zip(&mut chunk.numbers).filter(|(texts, _)| !texts.is_empty()) {
            *own = numbers_of(&texts, kernel, function.stored())?;
        }
        Ok(())
    })?;
    Ok(Some((numbers, reservation)))
}

fn numbers_of(texts: &[Bytes], kernel: TextKernel, stored: ColumnType) -> Result<Vec<i64>> {
    let mut numbers = Vec::with_capacity(texts.len());
    // The kernel reads a bit more than the last text.
    let (mut batch, mut results) = ([Bytes::default(); BATCH + TEXT_SLACK / size_of::<Bytes>()], [0i64; BATCH + ROWS_PER_STEP]);
    for texts in texts.chunks(BATCH) {
        batch[..texts.len()].copy_from_slice(texts);
        unsafe { kernel.run(batch.as_ptr(), texts.len(), results.as_mut_ptr().cast(), &mut WorkBuffers::default())? };
        match stored {
            ColumnType::Int32 => numbers.extend(unsafe { from_raw_parts(results.as_ptr().cast::<i32>(), texts.len()) }.iter().map(|number| *number as i64)),
            _ => numbers.extend_from_slice(&results[..texts.len()]),
        }
    }
    Ok(numbers)
}

/// All of them, but only once if the same one comes several times in a row. The strings stay for as long as the rows.
fn texts_of<'a>(chunk: &'a Chunk) -> impl Iterator<Item = &'a [u8]> {
    let of_order = |texts: &'a Vec<Bytes>| {
        let is_new = |at: &usize| *at == 0 || texts[*at] != texts[at - 1];
        (0..texts.len()).filter(is_new).map(|at| unsafe { texts[at].bytes() })
    };
    chunk.texts.iter().flat_map(of_order)
}

/// All different ones, in order.
fn different<'a>(chunks: &'a [&mut Chunk], threads: usize, cancel: &Cancel) -> Result<Vec<&'a [u8]>> {
    // Most of them already differ in their first bytes.
    let mut lists = each(chunks.iter(), threads, cancel, |chunk| {
        let mut texts: Vec<(u64, &[u8])> = texts_of(chunk).map(|text| (start_of(text), text)).collect();
        texts.sort_unstable();
        texts.dedup();
        Ok(texts)
    })?;
    while lists.len() > 1 {
        lists = each(lists.chunks(2), threads, cancel, |pair| Ok(if let [a, b] = pair { merged(a, b) } else { pair[0].clone() }))?;
    }
    Ok(lists.pop().unwrap_or_default().into_iter().map(|(_, text)| text).collect())
}

fn merged<'a>(mut a: &[(u64, &'a [u8])], mut b: &[(u64, &'a [u8])]) -> Vec<(u64, &'a [u8])> {
    let mut all = Vec::with_capacity(a.len() + b.len());
    while let ([first, ..], [other, ..]) = (a, b) {
        let order = first.cmp(other);
        all.push(if order == Ordering::Greater { *other } else { *first });
        (a, b) = (&a[(order != Ordering::Greater) as usize..], &b[(order != Ordering::Less) as usize..]);
    }
    all.extend(a.iter().chain(b));
    all
}

/// Runs something for each of them on several threads, and returns the results in order.
fn each<T: Send, R: Send + Default>(tasks: impl ExactSizeIterator<Item = T>, threads: usize, cancel: &Cancel, run: impl Fn(T) -> Result<R> + Sync) -> Result<Vec<R>> {
    let results: Vec<Mutex<R>> = (0..tasks.len()).map(|_| Mutex::default()).collect();
    let run = |(): &mut (), (task, result): (T, &Mutex<R>)| {
        *result.lock().unwrap() = run(task)?;
        Ok(())
    };
    in_parallel(threads.min(results.len()).max(1), tasks.zip(&results), cancel, || Ok(()), run)?;
    Ok(results.into_iter().map(|result| result.into_inner().unwrap()).collect())
}
