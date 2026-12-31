//! Tables and views as the [engine](Table) wants them: what's certain about them, and parts for its threads.

use crate::{
    Error,
    catalog::Relation,
    conditions::Filter,
    read::PartReader,
    scan::{Part as Rows, Plan, Scan, Snapshot},
    types::{Reading as ReadingColumn, readable, schema},
};
use extension::{Counted, Estimate, Fetch, NeededFiles, Part, PassOn, ReadWith, Reader, Reading, Result, Schema, Table, Thread, Zone};
use futures_util::{StreamExt, stream};
use std::sync::Arc;

/// About how many rows a page has, if nobody has counted them. That's the case until the first `ANALYZE`.
const USUAL_ROWS: f64 = 80.0;

/// With fewer pages, one thread is done before others could start.
const FEW_PAGES: u64 = 64;

/// How many bytes can wait for our threads. The server and the network are slower than these, so there's rarely more than a few buffers.
const AHEAD: usize = 64 << 20;

/// A table or a view, as it was in a [`Snapshot`].
pub struct RemoteTable {
    snapshot: Arc<Snapshot>,
    relation: Relation,
    /// The columns that can be read, as they are numbered in the schema.
    columns: Vec<(usize, ReadingColumn)>,
    schema: Schema,
}

impl RemoteTable {
    /// Moments are shown in this time zone.
    pub fn new(snapshot: Arc<Snapshot>, relation: Relation, zone: Zone) -> RemoteTable {
        // Later rows aren't in the snapshot, so a table never has more. A view can have any number of them, and nobody knows how many.
        let most = relation.pages.map_or(u32::MAX as usize, |pages| usize::try_from(pages.all.saturating_mul(pages.rows)).unwrap_or(usize::MAX));
        let mut schema = schema(&relation.columns, most, zone);
        if let Some(estimated) = relation.estimated_rows.or(relation.pages.map(|pages| pages.all as f64 * USUAL_ROWS)) {
            schema.facts.estimated_rows = Estimate((estimated as usize).min(most));
        }
        RemoteTable { columns: readable(&relation.columns, zone), snapshot, relation, schema }
    }

    /// With the name of the table, because the engine only knows the one of the query.
    fn error(&self, error: Error) -> extension::Error {
        let Relation { schema, name, .. } = &self.relation;
        extension::Error::Unreadable(format!("{schema}.{name}: {error}"))
    }
}

impl Table for RemoteTable {
    fn schema(&self) -> Schema {
        self.schema.clone()
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let columns: Vec<_> = with.wanted.columns.iter().map(|wanted| {
            let (number, reading) = self.columns[wanted.number].clone();
            (number, if wanted.ty.is_large() { reading.into_large() } else { reading })
        }).collect();
        let plan = Arc::new(Plan::new(&self.relation, &columns, Filter::default(), None));
        let (scan, table) = (Scan::new(self.snapshot.clone(), plan.clone()), self.clone());
        // Whoever drops the stream also stops the scan.
        let parts = stream::unfold((Some(scan), with.first), move |(scan, number)| {
            let table = table.clone();
            async move {
                let mut scan = scan?;
                match scan.next().await {
                    Ok(Some(rows)) => {
                        let fetch = Fetch::brought(number, rows.rows.memory());
                        Some((Ok((Part::new(0, OwnPart { number, rows }), fetch)), (Some(scan), number + 1)))
                    }
                    Ok(None) => None,
                    Err(error) => Some((Err(table.error(error)), (None, number))),
                }
            }
        });
        let each = PartReader::new(plan.clone()).memory();
        Reading { each, ahead: [AHEAD.min(with.most); 2], ..Reading::new(None, parts.boxed(), TableReader { table: self, plan, with }, &with) }
    }

    fn has_large_decimals(&self) -> bool {
        true
    }

    fn is_for_one_thread(&self, _: &[bool]) -> bool {
        self.relation.pages.is_some_and(|pages| pages.all <= FEW_PAGES)
    }
}

/// Some rows on their way to a thread.
struct OwnPart {
    number: usize,
    rows: Rows,
}

struct TableReader<'s> {
    table: Arc<RemoteTable>,
    plan: Arc<Plan>,
    with: ReadWith<'s>,
}

/// What a thread keeps for its next part, which is usually from the same scan.
#[derive(Default)]
struct Kept {
    reader: Option<PartReader>,
    counted: Counted,
}

impl Reader for TableReader<'_> {
    fn run(&self, part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()> {
        let OwnPart { number, rows } = *part.own.downcast().expect("`read` has put it there");
        let is_done = || self.with.progress.is_stopped() || !self.with.progress.needs(number);
        if is_done() {
            return Ok(());
        }
        let Kept { reader, counted } = thread.own.get();
        if reader.as_ref().is_none_or(|reader| !Arc::ptr_eq(reader.plan(), &self.plan)) {
            *reader = Some(PartReader::new(self.plan.clone()));
        }
        let reader = reader.as_mut().expect("it was just made");
        reader.start(rows);
        to.start_morsel(number);
        let mut start = 0;
        while !is_done() {
            let count = reader.next().map_err(|error| self.table.error(error))?;
            if count == 0 {
                break;
            }
            // Lists can take more than the rows, but not many times as much.
            counted.grow_to(reader.memory(), thread.memory);
            // SAFETY: the kernel has made values for all of these rows, with room for a whole batch. Texts are in the rows or in the reader, with enough bytes after each of them.
            #[allow(unsafe_code)]
            unsafe {
                to.batch(reader, start..start + count)?
            };
            start += count;
        }
        reader.stop();
        to.end_morsel();
        Ok(())
    }
}
