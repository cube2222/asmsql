//! Tables and views as the [engine](Table) wants them: what's certain about them, and parts for its threads.

use crate::{
    Error,
    catalog::{Relation, RelationKind, RemoteColumn},
    conditions::{Filter, MOST_KEYS, only},
    groups::{Grouped, can_be_sorted, compared},
    read::PartReader,
    rows::SIZE,
    scan::{CONNECTIONS, MOST_BY_INDEX, Part as Rows, Plan, Scan, Snapshot},
    types::{Reading as ReadingColumn, readable, schema},
};
use extension::{Comparison, Counted, Estimate, FEW_KEYS, Fetch, FirstRows, Grouping, Hints, Memory, NeededFiles, NullCondition, OrderedBy, Part, PassOn, Preparing, ReadWith, Reader, Reading, Result, Schema, Table, Taken, Thread, Zone};
use futures_util::{StreamExt, stream};
use std::{collections::BTreeSet, sync::{Arc, Mutex, OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}}};
use tokio::sync::Notify;

/// About how many rows a page has, if nobody has counted them. That's the case until the first `ANALYZE`.
const USUAL_ROWS: f64 = 80.0;

/// If more than this part of the rows are needed of each range, they can all come.
const MOST_FIRST: f64 = 0.01;

/// With fewer pages, one thread is done before others could start.
const FEW_PAGES: u64 = 64;

/// How many pages a sample has. That's several thousand rows.
const SAMPLED_PAGES: u64 = 100;

/// If an index finds no more than this part of the rows, the server certainly uses it, by its usual costs.
const FEW_ROWS: f64 = 0.002;

/// How many keys an index gets at a time. With 10,000 at once, the server goes through the whole table instead, and that takes far longer than ten times as long as this.
const KEYS_AT_ONCE: usize = 1000;

/// Without an index, all keys are a part of each query for a range of pages. In a smaller table, these ranges are smaller, so it can have one key for so many pages.
const PAGES_FOR_KEY: usize = 2;

/// With an index, a key takes about half as long as reading a page. So with more than this for each of them, the server had better read everything. Whether an index is really worth it is only decided once
/// the keys are there.
const KEYS_FOR_PAGE: usize = 2;
const MOST_BY_KEYS: usize = 1_000_000;

/// From this correlation on, similar values are next to each other in the table. Then the server reads far fewer pages for them, and an index is worth it for a larger part of the rows.
const IN_ORDER: f64 = 0.9;
const MOST_IN_ORDER: f64 = 0.15;

/// If the server expects a larger part of the rows than this, it's not worth counting them.
const FAR_TOO_MANY: f64 = 1.0;

/// If more than this part of the keys in the table is needed, a list of them hardly leaves anything out.
const MOST_OF_KEYS: f64 = 0.5;

/// How many bytes can wait for our threads. The server and the network are slower than these, so there's rarely more than a few buffers.
const AHEAD: usize = 64 << 20;

/// A table or a view, as it was in a [`Snapshot`].
pub struct RemoteTable {
    snapshot: Arc<Snapshot>,
    relation: Relation,
    /// The columns that can be read, as they are numbered in the schema.
    columns: Vec<(usize, ReadingColumn)>,
    schema: Schema,
    /// The best way for some conditions, if the server was asked about that or if it's clear.
    known: Mutex<Vec<(Filter, usize, Way)>>,
}

/// How a table is read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// In ranges of pages.
    Pages,
    /// With a single query, which uses an index.
    Index,
    /// The same with [some of the keys](RemoteTable::parts) for each query.
    Parts,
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
        RemoteTable { columns: readable(&relation.columns, zone), snapshot, relation, schema, known: Mutex::default() }
    }

    /// Whether nobody knows how many rows there are, as for a view.
    fn is_unknown(&self) -> bool {
        self.relation.pages.is_none() && self.relation.estimated_rows.is_none()
    }

    /// A query that somebody has written, whose columns have these names.
    pub async fn of_query(snapshot: &Arc<Snapshot>, text: &str, zone: Zone) -> crate::Result<RemoteTable> {
        let (relation, names) = snapshot.relation_of(text).await?;
        let mut table = RemoteTable::new(snapshot.clone(), relation, zone);
        // Others are only for columns that we can't read.
        let name_of = |own: &str| table.relation.columns.iter().position(|column| column.name == own).map(|number| names[number].clone());
        let found: Vec<String> = table.schema.names.iter().map(|own| name_of(own).expect("it's one of them")).collect();
        table.schema.names = found;
        Ok(table)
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

    /// Whether a list of so many keys is worth it as a condition for each range.
    fn is_worth_it(&self, column: usize, keys: usize) -> bool {
        let of_pages = self.relation.pages.map_or(0, |pages| pages.all as usize / PAGES_FOR_KEY);
        keys <= KEYS_AT_ONCE || keys <= of_pages.clamp(FEW_KEYS, MOST_KEYS) && self.different(column).is_none_or(|different| keys as f64 <= different * MOST_OF_KEYS)
    }

    /// What the server can use of the hints, in a single query or in one for each range. For long lists of keys, that's only the smallest and largest one.
    fn filter(&self, hints: &Hints) -> Filter {
        let (all, mut hints) = (count_keys(hints), hints.clone());
        hints.key_conditions.retain(|condition| self.is_worth_it(condition.column, condition.numbers.len()));
        hints.text_key_conditions.retain(|condition| self.is_worth_it(condition.column, condition.texts.len()));
        let filter = Filter::new(&hints, self.snapshot.is_utf8(), |number| {
            let (number, reading) = &self.columns[number];
            (&self.relation.columns[*number], reading)
        });
        if count_keys(&hints) < all { filter.roughly() } else { filter }
    }

    /// Whether there's an index about a column with a condition. If not, nobody has to ask the server whether it would use one.
    fn has_index_for(&self, hints: &Hints) -> bool {
        let numbers = hints.conditions.iter().map(|condition| condition.column).chain(hints.key_conditions.iter().map(|condition| condition.column));
        let texts = hints.text_conditions.iter().map(|condition| condition.column).chain(hints.text_key_conditions.iter().map(|condition| condition.column));
        let nulls = hints.null_conditions.iter().map(|condition| condition.column);
        let columns: BTreeSet<usize> = numbers.chain(texts).chain(nulls).map(|column| self.columns[column].0).collect();
        // Partitions can have indexes of their own.
        self.relation.kind == RelationKind::Partitioned || self.relation.indexes.iter().any(|index| index.columns.iter().flatten().any(|column| columns.contains(column)))
    }

    /// Whether there are certainly so few rows with these keys that the server uses an index for them.
    fn has_few_rows(&self, hints: &Hints) -> bool {
        let numbers = hints.conditions.iter().filter(|condition| condition.op == Comparison::Eq).map(|condition| (condition.column, 1));
        let texts = hints.text_conditions.iter().filter(|condition| !condition.negated && only(&condition.range).is_some()).map(|condition| (condition.column, 1));
        let lists = hints.key_conditions.iter().map(|condition| (condition.column, condition.numbers.len()));
        let lists_of_texts = hints.text_key_conditions.iter().map(|condition| (condition.column, condition.texts.len()));
        let mut keys = numbers.chain(texts).chain(lists).chain(lists_of_texts).filter(|(_, count)| *count <= KEYS_AT_ONCE);
        let Some(rows) = self.relation.estimated_rows.filter(|rows| *rows > 0.0) else { return false };
        keys.any(|(place, count)| {
            let column = self.columns[place].0;
            let of_key = self.relation.indexes.iter().filter(|index| index.method == "btree" && !index.is_partial && index.columns.first() == Some(&Some(column))).map(|index| {
                if index.is_unique && index.columns.len() == 1 {
                    return 1.0 / rows;
                }
                // Without statistics, any of them could be common.
                self.relation.columns[column].estimates.as_ref().filter(|known| known.different != 0.0).map_or(1.0, |known| {
                    known.most_common.max(1.0 / self.different(place).unwrap_or(1.0))
                })
            });
            of_key.fold(1.0, f64::min) * count as f64 <= FEW_ROWS
        })
    }

    /// The longest list of keys for which there's an index, if it's too long for a single query.
    fn many_keys(&self, hints: &Hints) -> Option<ManyKeys> {
        let numbers = hints.key_conditions.iter().enumerate().map(|(place, condition)| ManyKeys { column: condition.column, place, are_texts: false, count: condition.numbers.len() });
        let texts = hints.text_key_conditions.iter().enumerate().map(|(place, condition)| ManyKeys { column: condition.column, place, are_texts: true, count: condition.texts.len() });
        let has_index = |column: usize| self.relation.indexes.iter().any(|index| index.method == "btree" && !index.is_partial && index.columns.first() == Some(&Some(self.columns[column].0)));
        numbers.chain(texts).filter(|keys| keys.count > KEYS_AT_ONCE && has_index(keys.column)).max_by_key(|keys| keys.count)
    }

    /// The same hints with only some of these keys, by their places.
    fn with_keys(&self, hints: &Hints, keys: &ManyKeys, places: impl Iterator<Item = usize>) -> Filter {
        let mut hints = hints.clone();
        if keys.are_texts {
            let all = &mut hints.text_key_conditions[keys.place].texts;
            *all = places.map(|place| all[place].clone()).collect();
        } else {
            let all = &mut hints.key_conditions[keys.place].numbers;
            *all = places.map(|place| all[place]).collect();
        }
        self.filter(&hints)
    }

    /// Filters that together are the one for these hints, each with as many of the keys as an index can take.
    fn parts(&self, hints: &Hints, keys: &ManyKeys) -> Vec<Filter> {
        let starts = (0..keys.count).step_by(KEYS_AT_ONCE);
        starts.map(|start| self.with_keys(hints, keys, start..keys.count.min(start + KEYS_AT_ONCE))).filter(|part| !part.is_never).collect()
    }

    /// Whether an index is best for that many keys, some at a time. `None` if the server can't be asked right now.
    async fn is_for_parts(&self, hints: &Hints, keys: &ManyKeys) -> crate::Result<Option<bool>> {
        // Other conditions make no difference for what the index has to find.
        let only_keys = match keys.are_texts {
            true => Hints { text_key_conditions: vec![hints.text_key_conditions[keys.place].clone()], ..Hints::default() },
            false => Hints { key_conditions: vec![hints.key_conditions[keys.place].clone()], ..Hints::default() },
        };
        // From everywhere, so that they're like all the others.
        let step = keys.count.div_ceil(KEYS_AT_ONCE);
        let sample = self.with_keys(&only_keys, &ManyKeys { place: 0, ..*keys }, (0..keys.count).step_by(step));
        let plan = Plan::new(&self.relation, &self.columns, sample, None);
        let Some(expected) = self.snapshot.explain(&[&plan]).await?.first().copied() else { return Ok(None) };
        let known = self.relation.columns[self.columns[keys.column].0].estimates.as_ref();
        let most = if known.and_then(|known| known.order).is_some_and(|order| order.abs() > IN_ORDER) { MOST_IN_ORDER } else { MOST_BY_INDEX };
        let part = |found: f64| self.relation.estimated_rows.map_or(0.0, |rows| found * step as f64 / rows);
        if !expected.uses_index || part(expected.found) <= most {
            return Ok(Some(expected.uses_index));
        }
        // The server is often wrong about how many different values there are, above all if similar ones are next to each other. Then it expects several times as many rows. With an index, counting them
        // takes a few milliseconds, and reading everything would take far longer.
        if part(expected.found) > FAR_TOO_MANY {
            return Ok(Some(false));
        }
        Ok(self.snapshot.count(&plan).await?.map(|count| part(count as f64) <= most))
    }

    fn known_way(&self, filter: &Filter, hints: &Hints) -> Option<Way> {
        let keys = count_keys(hints);
        self.known.lock().unwrap().iter().find(|(known, count, _)| *count == keys && known == filter).map(|(.., way)| *way)
    }

    /// Asks the server whether it would use an index, if that isn't clear.
    async fn decide(&self, hints: &Hints, memory: &dyn Memory) -> Result<()> {
        let filter = self.filter(hints);
        let plan = Plan::new(&self.relation, &self.columns, filter.clone(), None);
        // Small tables and views are a single query anyway.
        if filter.is_empty() || filter.is_never || !plan.has_ranges() || !self.has_index_for(hints) || self.known_way(&filter, hints).is_some() {
            return Ok(());
        }
        let failed = |error| self.error(error);
        let way = if self.has_few_rows(hints) {
            Way::Index
        } else if let Some(keys) = self.many_keys(hints) {
            match self.is_for_parts(hints, &keys).await.map_err(failed)? {
                Some(true) => {
                    // All of them are made before the first one is sent.
                    Taken::new(self.parts(hints, &keys).iter().map(Filter::memory).sum(), memory)?.keep();
                    Way::Parts
                }
                Some(false) => Way::Pages,
                None => return Ok(()),
            }
        } else {
            let Some(expected) = self.snapshot.explain(&[&plan]).await.map_err(failed)?.first().copied() else { return Ok(()) };
            if expected.is_for_index(&self.relation) { Way::Index } else { Way::Pages }
        };
        self.known.lock().unwrap().push((filter, count_keys(hints), way));
        Ok(())
    }

    /// The same plan, but read in the way that was [decided on](Self::decide) for these conditions.
    fn with_best_way(&self, mut plan: Plan, hints: &Hints, with: &ReadWith) -> Plan {
        let how = match self.known_way(&plan.filter, hints) {
            Some(Way::Index) => {
                plan.use_index();
                ""
            }
            Some(Way::Parts) => {
                plan.use_index_for_parts(self.many_keys(hints).map_or(vec![], |keys| self.parts(hints, &keys)));
                ", some keys at a time"
            }
            _ if plan.has_ranges() => ", some pages at a time",
            _ => "",
        };
        with.progress.note(&|| format!("PostgreSQL is asked for `{}`{how}", plan.description()));
        plan
    }

    /// The columns that are needed.
    fn reading(&self, with: &ReadWith) -> Vec<(usize, ReadingColumn)> {
        with.wanted.columns.iter().map(|wanted| {
            let (number, reading) = self.columns[wanted.number].clone();
            (number, if wanted.ty.is_large() { reading.into_large() } else { reading })
        }).collect()
    }

    /// Starts to read what the server is asked for.
    fn start<'s>(self: Arc<Self>, plan: Plan, with: ReadWith<'s>) -> Reading<'s> {
        let hints = &with.wanted.hints;
        let plan = Arc::new(plan);
        let (scan, table) = (Scan::new(self.snapshot.clone(), plan.clone()), self.clone());
        let (in_use, progress) = (Arc::new(InUse::default()), with.progress.clone());
        // Whoever drops the stream also stops the scan.
        let parts = stream::unfold((Some(scan), with.first), move |(scan, number)| {
            let (table, in_use, progress) = (table.clone(), in_use.clone(), progress.clone());
            async move {
                let mut scan = scan?;
                // The engine asks for the next part before it knows whether the rows of this one are enough.
                while scan.is_careful() && in_use.count.load(Relaxed) > 0 {
                    in_use.less.notified().await;
                }
                let next = scan.next().await;
                if let Some(note) = scan.take_note() {
                    progress.note(&|| note.clone());
                }
                match next {
                    Ok(Some(rows)) => {
                        let fetch = Fetch::brought(number, rows.rows.memory());
                        in_use.count.fetch_add(1, Relaxed);
                        Some((Ok((Part::new(0, OwnPart { number, rows, _counted: Counts(in_use) }), fetch)), (Some(scan), number + 1)))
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

    /// With the name of the table, because the engine only knows the one of the query.
    fn error(&self, error: Error) -> extension::Error {
        let Relation { schema, name, kind, .. } = &self.relation;
        let name = if *kind == RelationKind::Query { name.clone() } else { format!("{schema}.{name}") };
        extension::Error::Unreadable(format!("{name}: {error}"))
    }
}

impl Table for RemoteTable {
    fn schema(&self) -> Schema {
        self.schema.clone()
    }

    fn prepare<'s>(self: Arc<Self>, hints: &'s Hints, memory: &'s dyn Memory) -> Preparing<'s> {
        Box::pin(async move { self.decide(hints, memory).await })
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let columns = self.reading(&with);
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
            plan.can_end_early = hints.can_end_early;
            self.with_best_way(plan, hints, &with)
        };
        self.start(plan, with)
    }

    /// By the statistics.
    fn different(&self, column: usize) -> Option<f64> {
        let known = self.relation.columns[self.columns.get(column)?.0].estimates.as_ref()?.different;
        if known < 0.0 { Some(-known * self.relation.estimated_rows?) } else { Some(known).filter(|known| *known > 0.0) }
    }

    fn is_exact(&self, conditions: &Hints) -> bool {
        self.filter(conditions).is_exact()
    }

    fn first_rows(self: Arc<Self>, wanted: &FirstRows) -> Option<Arc<dyn Table>> {
        debug_assert!(self.is_exact(&wanted.conditions), "{:?}", wanted.conditions);
        let has_order = |by: &OrderedBy| self.columns.get(by.column).is_some_and(|(_, reading)| can_be_sorted(reading) && (self.snapshot.is_utf8() || !reading.ty.is_text()));
        // Each range returns so many.
        let are_few = self.relation.pages.is_none() || self.relation.estimated_rows.is_none_or(|all| wanted.rows as f64 <= all * MOST_FIRST);
        if !are_few || !wanted.order.iter().all(has_order) {
            return None;
        }
        let mut schema = self.schema.clone();
        schema.facts.estimated_rows = Estimate(wanted.rows.min(schema.facts.estimated_rows.0));
        Some(Arc::new(FirstRowsTable { of: self, wanted: wanted.clone(), schema, has_index: OnceLock::new() }))
    }

    fn grouped(self: Arc<Self>, wanted: &Grouping) -> Option<Arc<dyn Table>> {
        debug_assert!(self.is_exact(&wanted.conditions), "{:?}", wanted.conditions);
        let groups = Grouped::new(&self.relation, &self.columns, &wanted.keys, &wanted.partial)?;
        if groups.are_too_many() {
            return None;
        }
        let mut conditions = wanted.conditions.clone();
        conditions.add_conditions(wanted.hints.clone());
        let schema = groups.schema(self.schema.facts.most_rows);
        let keys = wanted.keys.iter().map(|key| key.rounding.is_none().then_some(key.column)).collect();
        Some(Arc::new(GroupedTable { of: self, conditions, keys, groups, schema }))
    }

    /// A query can have `random()` in it, or anything else that returns something new each time.
    fn is_repeatable(&self) -> bool {
        self.relation.kind != RelationKind::Query
    }

    fn has_large_decimals(&self) -> bool {
        true
    }

    /// The more pages it has, the more keys are faster than reading all of them.
    fn most_keys(&self) -> usize {
        let Some(pages) = self.relation.pages else { return FEW_KEYS };
        let has_index = self.relation.indexes.iter().any(|index| index.method == "btree" && !index.is_partial);
        let (keys, most) = if has_index { (pages.all as usize * KEYS_FOR_PAGE, MOST_BY_KEYS) } else { (pages.all as usize / PAGES_FOR_KEY, MOST_KEYS) };
        keys.clamp(FEW_KEYS, most)
    }

    fn is_for_one_thread(&self, _: &[bool]) -> bool {
        self.relation.pages.is_some_and(|pages| pages.all <= FEW_PAGES)
    }
}

/// Groups that the server makes of a table, for one range of pages after the other.
struct GroupedTable {
    of: Arc<RemoteTable>,
    /// All other rows make no difference.
    conditions: Hints,
    /// The columns of the table that its first ones are, unless they are rounded.
    keys: Vec<Option<usize>>,
    groups: Grouped,
    schema: Schema,
}

impl GroupedTable {
    /// Together with what's only known by now, such as the keys of a join. That's the same for all rows of a group.
    fn with_conditions(&self, hints: &Hints) -> Hints {
        let mut all = self.conditions.clone();
        all.add_conditions(hints.about(&|column| *self.keys.get(column)?));
        all
    }
}

impl Table for GroupedTable {
    fn schema(&self) -> Schema {
        self.schema.clone()
    }

    fn prepare<'s>(self: Arc<Self>, hints: &'s Hints, memory: &'s dyn Memory) -> Preparing<'s> {
        Box::pin(async move { self.of.decide(&self.with_conditions(hints), memory).await })
    }

    fn most_keys(&self) -> usize {
        self.of.most_keys()
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let RemoteTable { relation, .. } = &*self.of;
        let columns: Vec<usize> = with.wanted.columns.iter().map(|wanted| wanted.number).collect();
        let conditions = self.with_conditions(&with.wanted.hints);
        let mut plan = self.groups.plan(relation, &columns, self.of.filter(&conditions));
        for (number, wanted) in with.wanted.columns.iter().enumerate().filter(|(_, wanted)| wanted.ty.is_large()) {
            debug_assert!(plan.columns[number].reading.ty.can_be_large(), "{:?}", wanted.ty);
            plan.make_large(number);
        }
        let plan = self.of.with_best_way(plan, &conditions, &with);
        self.of.clone().start(plan, with)
    }

    fn is_repeatable(&self) -> bool {
        self.of.is_repeatable()
    }

    fn has_large_decimals(&self) -> bool {
        true
    }

    fn is_for_one_thread(&self, needed: &[bool]) -> bool {
        self.of.is_for_one_thread(needed)
    }
}

/// The first rows of a table in some order, or of each range of its pages.
struct FirstRowsTable {
    of: Arc<RemoteTable>,
    wanted: FirstRows,
    schema: Schema,
    /// Whether the server finds them with an index, once it was asked.
    has_index: OnceLock<bool>,
}

impl FirstRowsTable {
    /// Without any index, so for each range.
    fn plan(&self, columns: &[(usize, ReadingColumn)]) -> Plan {
        let mut plan = Plan::new(&self.of.relation, columns, self.of.filter(&self.wanted.conditions), None);
        plan.only_first(self.order(false), self.wanted.rows);
        plan
    }

    /// The same with an index. Going backwards, it has nulls first, and we usually want them last. So these get a query of their own.
    fn plan_with_index(&self, columns: &[(usize, ReadingColumn)]) -> Plan {
        let mut plan = self.plan(columns);
        let OrderedBy { column, descending, nulls_first } = self.wanted.order[0];
        if self.of.relation.columns[self.of.columns[column].0].is_never_null || descending == nulls_first {
            plan.use_index();
            return plan;
        }
        let with = |is_null: bool| {
            let mut conditions = self.wanted.conditions.clone();
            conditions.null_conditions.push(NullCondition { column, is_null });
            self.of.filter(&conditions)
        };
        plan.only_first(self.order(true), self.wanted.rows);
        plan.one_after_the_other([with(nulls_first), with(!nulls_first)]);
        plan
    }

    fn order(&self, first_is_not_null: bool) -> String {
        let keys = self.wanted.order.iter().enumerate().map(|(number, OrderedBy { column, descending, nulls_first })| {
            let (place, reading) = &self.of.columns[*column];
            let RemoteColumn { name, is_never_null, .. } = &self.of.relation.columns[*place];
            // If nothing else is said, the server has nulls first if it's descending.
            let nulls = match (is_never_null | (number == 0 && first_is_not_null), nulls_first) {
                (false, first) if first != descending => if *first { " NULLS FIRST" } else { " NULLS LAST" },
                _ => "",
            };
            format!("{}{}{nulls}", compared(name, reading), if *descending { " DESC" } else { "" })
        });
        format!("ORDER BY {}", keys.collect::<Vec<_>>().join(", "))
    }

    /// Whether there's an index that could have this order. The server still has to say whether it would use it.
    fn could_have_index(&self) -> bool {
        let first = self.of.columns[self.wanted.order[0].column].0;
        let Relation { kind, indexes, .. } = &self.of.relation;
        *kind == RelationKind::Partitioned || self.of.has_index_for(&self.wanted.conditions) || indexes.iter().any(|index| index.method == "btree" && index.columns.first() == Some(&Some(first)))
    }
}

impl Table for FirstRowsTable {
    fn schema(&self) -> Schema {
        self.schema.clone()
    }

    fn prepare<'s>(self: Arc<Self>, _: &'s Hints, _: &'s dyn Memory) -> Preparing<'s> {
        Box::pin(async move {
            let plan = self.plan_with_index(&self.of.columns);
            let Some(pages) = self.of.relation.pages.filter(|_| self.plan(&self.of.columns).has_ranges() && self.could_have_index() && self.has_index.get().is_none()) else { return Ok(()) };
            let Some(expected) = self.of.snapshot.explain(&[&plan]).await.map_err(|error| self.of.error(error))?.first().copied() else { return Ok(()) };
            // Several connections share the other way.
            self.has_index.get_or_init(|| expected.uses_index && expected.cost <= pages.all as f64 / CONNECTIONS as f64);
            Ok(())
        })
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let columns = self.of.reading(&with);
        let plan = if self.has_index.get() == Some(&true) { self.plan_with_index(&columns) } else { self.plan(&columns) };
        with.progress.note(&|| format!("PostgreSQL is asked for `{}`{}", plan.description(), if plan.has_ranges() { ", some pages at a time" } else { "" }));
        self.of.clone().start(plan, with)
    }

    fn is_repeatable(&self) -> bool {
        self.of.is_repeatable()
    }

    fn has_large_decimals(&self) -> bool {
        true
    }

    fn is_for_one_thread(&self, _: &[bool]) -> bool {
        true
    }
}

/// A list of keys in some hints.
struct ManyKeys {
    column: usize,
    /// Where it is among those with numbers or with texts.
    place: usize,
    are_texts: bool,
    count: usize,
}

/// Filters without their lists can look the same although they aren't.
fn count_keys(hints: &Hints) -> usize {
    hints.key_conditions.iter().map(|condition| condition.numbers.len()).chain(hints.text_key_conditions.iter().map(|condition| condition.texts.len())).sum()
}

/// Some rows on their way to a thread.
struct OwnPart {
    number: usize,
    rows: Rows,
    _counted: Counts,
}

/// How many parts there are that no thread is done with.
#[derive(Default)]
struct InUse {
    count: AtomicUsize,
    less: Notify,
}

/// One of them.
struct Counts(Arc<InUse>);

impl Drop for Counts {
    fn drop(&mut self) {
        self.0.count.fetch_sub(1, Relaxed);
        self.0.less.notify_one();
    }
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
        // It counts until the end of this.
        let OwnPart { number, rows, _counted } = *part.own.downcast().expect("`read` has put it there");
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
