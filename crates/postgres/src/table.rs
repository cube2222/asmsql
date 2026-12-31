//! Tables and views as the [engine](Table) wants them: what's certain about them, and parts for its threads.

use crate::{
    Error,
    catalog::{Relation, RelationKind},
    conditions::{Filter, only},
    read::PartReader,
    rows::SIZE,
    scan::{Part as Rows, Plan, Scan, Snapshot},
    types::{Reading as ReadingColumn, readable, schema},
};
use extension::{Comparison, Counted, Estimate, Fetch, Hints, Memory, NeededFiles, Part, PassOn, Preparing, ReadWith, Reader, Reading, Result, Schema, Table, Thread, Zone};
use futures_util::{StreamExt, stream};
use std::{collections::BTreeSet, sync::{Arc, Mutex}};

/// About how many rows a page has, if nobody has counted them. That's the case until the first `ANALYZE`.
const USUAL_ROWS: f64 = 80.0;

/// With fewer pages, one thread is done before others could start.
const FEW_PAGES: u64 = 64;

/// How many pages a sample has. That's several thousand rows.
const SAMPLED_PAGES: u64 = 100;

/// If a unique index has a condition with no more keys than this, the server certainly uses it.
const FEW_KEYS: usize = 100;

/// How many bytes can wait for our threads. The server and the network are slower than these, so there's rarely more than a few buffers.
const AHEAD: usize = 64 << 20;

/// A table or a view, as it was in a [`Snapshot`].
pub struct RemoteTable {
    snapshot: Arc<Snapshot>,
    relation: Relation,
    /// The columns that can be read, as they are numbered in the schema.
    columns: Vec<(usize, ReadingColumn)>,
    schema: Schema,
    /// Conditions about which the server was asked, and whether an index is best for them.
    asked: Mutex<Vec<(Filter, bool)>>,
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
        RemoteTable { columns: readable(&relation.columns, zone), snapshot, relation, schema, asked: Mutex::default() }
    }

    /// Whether nobody knows how many rows there are, as for a view.
    fn is_unknown(&self) -> bool {
        self.relation.pages.is_none() && self.relation.estimated_rows.is_none()
    }

    /// Asks the server about how many rows such tables have, all of them at once. Otherwise, a join would treat them as if they were huge. If it can't say that, reading them will tell why.
    pub async fn estimate(snapshot: &Arc<Snapshot>, tables: &mut [RemoteTable]) {
        let mut unknown: Vec<&mut RemoteTable> = tables.iter_mut().filter(|table| table.is_unknown()).collect();
        if unknown.is_empty() {
            return;
        }
        let plans: Vec<Plan> = unknown.iter().map(|table| Plan::new(&table.relation, &table.columns, Filter::default(), None)).collect();
        let expected = snapshot.explain(&plans.iter().collect::<Vec<_>>()).await.unwrap_or_default();
        for (table, expected) in unknown.iter_mut().zip(expected) {
            let facts = &mut table.schema.facts;
            facts.estimated_rows = Estimate((expected.rows as usize).min(facts.most_rows));
        }
    }

    /// What the server can use of the hints.
    fn filter(&self, hints: &Hints) -> Filter {
        Filter::new(hints, self.snapshot.is_utf8(), |number| {
            let (number, reading) = &self.columns[number];
            (&self.relation.columns[*number], reading)
        })
    }

    /// Whether there's an index about a column with a condition. If not, nobody has to ask the server whether it would use one.
    fn has_index_for(&self, hints: &Hints) -> bool {
        let numbers = hints.conditions.iter().map(|condition| condition.column).chain(hints.key_conditions.iter().map(|condition| condition.column));
        let texts = hints.text_conditions.iter().map(|condition| condition.column).chain(hints.text_key_conditions.iter().map(|condition| condition.column));
        let columns: BTreeSet<usize> = numbers.chain(texts).map(|column| self.columns[column].0).collect();
        // Partitions can have indexes of their own.
        self.relation.kind == RelationKind::Partitioned || self.relation.indexes.iter().any(|index| index.columns.iter().flatten().any(|column| columns.contains(column)))
    }

    /// Whether there are only a few rows, which an index finds.
    fn is_by_unique_key(&self, hints: &Hints) -> bool {
        let numbers = hints.conditions.iter().filter(|condition| condition.op == Comparison::Eq).map(|condition| (condition.column, 1));
        let texts = hints.text_conditions.iter().filter(|condition| !condition.negated && only(&condition.range).is_some()).map(|condition| (condition.column, 1));
        let lists = hints.key_conditions.iter().map(|condition| (condition.column, condition.numbers.len()));
        let lists_of_texts = hints.text_key_conditions.iter().map(|condition| (condition.column, condition.texts.len()));
        let mut keys = numbers.chain(texts).chain(lists).chain(lists_of_texts).filter(|(_, count)| *count <= FEW_KEYS).map(|(column, _)| self.columns[column].0);
        keys.any(|column| self.relation.indexes.iter().any(|index| index.is_unique && index.method == "btree" && index.columns == [Some(column)]))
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

    /// Asks the server whether it would use an index, if that isn't clear.
    fn prepare<'s>(self: Arc<Self>, hints: &'s Hints, _: &'s dyn Memory) -> Preparing<'s> {
        Box::pin(async move {
            let filter = self.filter(hints);
            let plan = Plan::new(&self.relation, &self.columns, filter.clone(), None);
            // Small tables and views are a single query anyway.
            if filter.is_empty() || filter.is_never || !plan.has_ranges() || !self.has_index_for(hints) || self.asked.lock().unwrap().iter().any(|(asked, _)| *asked == filter) {
                return Ok(());
            }
            if self.is_by_unique_key(hints) {
                self.asked.lock().unwrap().push((filter, true));
                return Ok(());
            }
            let expected = self.snapshot.explain(&[&plan]).await.map_err(|error| self.error(error))?;
            if let Some(expected) = expected.first() {
                self.asked.lock().unwrap().push((filter, expected.is_for_index(&self.relation)));
            }
            Ok(())
        })
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let columns: Vec<_> = with.wanted.columns.iter().map(|wanted| {
            let (number, reading) = self.columns[wanted.number].clone();
            (number, if wanted.ty.is_large() { reading.into_large() } else { reading })
        }).collect();
        let hints = &with.wanted.hints;
        let plan = if with.is_sample {
            let Some(plan) = Plan::sample(&self.relation, &columns, SAMPLED_PAGES) else {
                // The planner goes on without one. A view could take as long for a few rows as for all of them.
                let none = Err(extension::Error::Unsupported("a sample of a view in PostgreSQL".into()));
                let plan = Arc::new(Plan::new(&self.relation, &columns, Filter::default(), None));
                return Reading::new(None, stream::iter([none]).boxed(), TableReader { table: self, plan, with }, &with);
            };
            plan
        } else {
            let mut plan = Plan::new(&self.relation, &columns, self.filter(hints), hints.enough);
            if self.asked.lock().unwrap().iter().any(|(asked, uses_index)| *uses_index && *asked == plan.filter) {
                plan.use_index();
            }
            with.progress.note(&|| format!("PostgreSQL is asked for `{}`{}", plan.description(), if plan.has_ranges() { ", some pages at a time" } else { "" }));
            plan
        };
        let plan = Arc::new(plan);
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
        // If the first rows can be enough, others are only read once these are used.
        let first = if hints.enough.is_some() || hints.can_end_early { SIZE } else { AHEAD };
        Reading { each, ahead: [first, AHEAD].map(|bytes| bytes.min(with.most)), ..Reading::new(None, parts.boxed(), TableReader { table: self, plan, with }, &with) }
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
