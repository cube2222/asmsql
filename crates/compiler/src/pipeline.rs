//! Pipelines as lists of loops, as plain data. The code in `build` makes them from a plan.
//!
//! The arrows are pipelines. Without groups, there are two:
//!
//! ```text
//!                aggregate                                 output
//! table batches ───────────→ totals of each thread, added up ───────→ result row
//! ```
//!
//! With groups, there are several. Each partition has all groups with the same first bits of their hash:
//!
//! ```text
//!                aggregate                           merge                         output
//! table batches ───────────→ a thread's table ──────────────→ table of a partition ───────→ result rows
//!       │                           │ partition_groups ↑
//!       │ partition_rows            ↓                  │
//!       └─────────────────────→ partitions ────────────┘
//! ```
//!
//! Some queries group the groups again. For example, `COUNT(DISTINCT x)` first groups by the keys and `x`, and then only by
//! the keys. So once a partition of the first grouping is merged, its groups go into the second one like rows of a table:
//!
//! ```text
//!                                aggregate
//! table of a partition ─────────────────────────────────→ a thread's table of the next grouping
//!                      └────────────────────────────────→ its partitions
//!                              partition_rows
//! ```
//!
//! Plain queries only have the last one, straight from the batches of the table. If the result is sorted,
//! that pipeline makes rows to sort instead, and another one turns them into rows of the result.
//!
//! All pipelines over batches come in two versions. The first one gets all rows, and skips those that aren't
//! needed. For the other one, separate pipelines have found the rows that are needed, and only these are left:
//!
//! ```text
//! batch of the table ─────────────────────────────────────→ all
//!          │  filters
//!          └──────────→ numbers of rows → smaller batch ──→ left
//! ```
//!
//! This is better if few rows are needed, because the other columns only have to be read for these.
//!
//! With joins, each table has a [`Scan`] of its own, whose lookups are filters as well. See [`Joins`](crate::Joins).

use crate::{
    AddedUp, Arithmetic, BestOfGroups, Bounds, ColumnType, Comparison, Condition, ConstantText, Contents, DateFunction, Expr, FloatFunction, KeyCondition, NullCondition, KeyEnd, NumberForm, NumberSet, NumberTable, OffsetTable, Rank, RowFunction, TextCondition, TextKeyCondition, TextFunction,
    Type,
    conversion_can_fail, GroupHashing};
use std::{collections::BTreeSet, fmt, ops::Range, sync::Arc};

/// All that a query needs to run.
#[derive(Debug)]
pub struct Pipelines {
    pub scan: Scan,
    pub kind: Kind,
}

/// What is needed of a table: some of its columns, and only the rows that pass all filters.
#[derive(Debug)]
pub struct Scan {
    /// The columns of the table to read.
    pub columns: Vec<PipelineColumn>,
    /// Rows only matter if all of these are true. The loops check that as well, but the scan can use
    /// them to skip parts of the table.
    pub conditions: Vec<Condition>,
    pub text_conditions: Vec<TextCondition>,
    /// The same for everything about a single column with text, by its number. That's for columns that are the same in a whole file, such as its name.
    pub about_texts: Vec<(usize, Expr)>,
    pub key_conditions: Vec<KeyCondition>,
    pub text_key_conditions: Vec<TextKeyCondition>,
    pub null_conditions: Vec<NullCondition>,
    /// Whether rows of the table have to pass a filter, or need a match in another table.
    pub is_filtered: bool,
    /// Finds the rows that are needed. Each of these puts some of its rows into the buffer, and the next one only
    /// gets those. Empty if all rows are needed.
    pub filters: Vec<Pipeline>,
    /// How many of the first filters can run in any order. The others rely on what these have ruled out, so they come after
    /// them, in this order.
    pub any_order: usize,
    /// The numbers of those that only do something once there's a bound for the rows that are good enough. Until then, nobody has to run them.
    pub with_bound: Vec<usize>,
    /// These are filters as well, which can also run in any order, unless their key needs what others have found. Only for queries with joins. Then some of these filters and the keys
    /// of lookups can fail, but that only counts for rows that no other one rules out.
    pub lookups: Vec<Lookup>,
    /// What the last filters and lookups need of the tables in which rows were looked up. The positions of these come after all lookups.
    pub joined: Vec<JoinedColumn>,
    /// If set, only this many of the first rows of the table matter, also for errors.
    pub enough: Option<usize>,
    /// Whether the query probably doesn't need all of the table.
    pub can_end_early: bool,
    /// About how many rows somebody makes of each one, such as for a list. If there are many, fewer rows are enough work for a thread.
    pub per_row: usize,
    /// If only the best rows of the table matter. Not if something can fail, because then all rows have to be looked at.
    pub best_first: Option<BestFirst>,
    /// Whether nobody needs the result if it has as many rows as the limit allows. Whoever runs the query sets this.
    pub only_if_few: bool,
    /// Whether somebody looks for the rows again by their [place](Step::Place). Then the parts of the table that are skipped have a number as well.
    pub finds_places: bool,
}

/// Which rows are the best ones: as many as are needed by any of these keys.
#[derive(Clone, Debug)]
pub struct BestFirst {
    pub keys: Vec<FirstKey>,
    pub needed: usize,
    /// Whether these are groups. How many of them some rows have isn't known before they are read.
    pub are_groups: bool,
}

impl BestFirst {
    /// The same for a table where the columns have other numbers. `None` if it doesn't have all of them.
    pub fn with_columns(mut self, column: impl Fn(usize) -> Option<usize>) -> Option<Self> {
        for key in &mut self.keys {
            key.column = column(key.column)?;
        }
        Some(self)
    }
}

impl Scan {
    /// The numbers of the table's columns that it reads. What's only calculated from others has a number as well, but that can be any if it's made from constants.
    pub fn reads(&self) -> BTreeSet<usize> {
        self.columns.iter().filter(|column| !column.is_calculated(&self.columns)).map(|column| column.number).collect()
    }

    /// The positions of the columns that filters and lookups need, as far as they are from the table itself.
    pub fn read_by_filters(&self) -> BTreeSet<usize> {
        let pipelines = self.filters.iter().chain(self.lookups.iter().map(|lookup| &lookup.key.pipeline));
        pipelines.flat_map(|pipeline| pipeline.reads()).flat_map(|position| self.read_for(position)).collect()
    }

    fn read_for(&self, position: usize) -> Vec<usize> {
        let sources = match self.columns.get(position) {
            Some(column) if !column.is_calculated(&self.columns) => return vec![position],
            Some(column) => column.sources(&self.columns),
            None => match position.checked_sub(self.columns.len() + self.lookups.len()).map(|number| &self.joined[number].value) {
                Some(JoinedValue::Comparison(_, sides)) => sides.to_vec(),
                _ => vec![],
            },
        };
        sources.into_iter().flat_map(|source| self.read_for(source)).collect()
    }
}

/// Looks up rows in a table that was stored before. What it finds can be asked for like a column, whose position is the one after all
/// columns of the scan, plus the number of the lookup.
#[derive(Debug)]
pub struct Lookup {
    pub table: usize,
    pub key: KeyRows,
    pub keeps: Keeps,
    /// What else a row and one with the same key have to pass, so that they match.
    pub condition: Option<PairFilter>,
    /// If only one of the matches is needed, which one. Then what it finds is the number of that row, and not the one of a key.
    pub best: Option<Best>,
}

/// Which one of the rows with the same key is needed, in the order that a stored table has them in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Best {
    First,
    Last,
}

/// Conditions about a row of the table that is scanned, and one of a table that was stored. At least one of the two is there.
#[derive(Debug)]
pub struct PairFilter {
    /// If the rows with the same key are sorted, this says which of them can match.
    pub range: Option<RangeFilter>,
    /// All conditions that this doesn't cover.
    pub filter: Option<RowFilter>,
}

/// Conditions about rows that are joined.
#[derive(Debug)]
pub struct RowFilter {
    /// Its columns and filters, as if a single table had the columns of all.
    pub scan: Scan,
    /// Where each of its columns comes from.
    pub sources: Vec<ColumnSource>,
}

/// Between which two numbers the one that a stored table is sorted by has to be. Each end can be missing, but not both.
#[derive(Debug)]
pub struct RangeFilter {
    /// Makes the ends, first the smaller one, and then what the second number is compared with. Where one of them is null, nothing matches.
    pub ends: KeyRows,
    /// Where each column of that comes from.
    pub sources: Vec<ColumnSource>,
    pub from: Option<RangeEnd>,
    pub to: Option<RangeEnd>,
    /// Rows with this number or a larger one are never in the range. See [`StoredOrder`](crate::StoredOrder).
    pub null: Option<i64>,
    pub second: Option<SecondEnd>,
}

/// What a second number of each row in a range has to be. See [`StoredEnd`](crate::StoredEnd).
#[derive(Clone, Copy, Debug)]
pub struct SecondEnd {
    pub end: RangeEnd,
    /// Whether it has to be smaller than that. Otherwise, it has to be larger.
    pub is_smaller: bool,
    pub is_nullable: bool,
    /// Whether only the last row of each range can pass, because the periods of others with the same key never overlap with it.
    pub is_only_last: bool,
}

/// One end of a range.
#[derive(Clone, Copy, Debug)]
pub struct RangeEnd {
    /// Whether it's a part of the range itself.
    pub is_included: bool,
    /// What the number of each stored row needs to be increased by, before it's compared with the end. This never overflows.
    pub offset: i64,
}

/// Which rows are left after a lookup.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Keeps {
    /// Those with a match. The value is the number of the matching key.
    Matched,
    /// Those without one.
    Unmatched,
    /// All of them. The value is the number of the matching key, or the one after the last key if there's none.
    All,
    /// All of them. The value is 1 if there's a match, and 0 if there's none.
    Marked,
}

/// Where a column of rows that are joined comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColumnSource {
    /// The position of the same column, or of the same function of one, in the scan of the last table.
    Scan(usize),
    /// What a lookup of that scan has found, by its number.
    Lookup(usize),
    /// A column by its number in a table that was stored. If the query needs a function of it, that isn't calculated yet.
    Stored { table: usize, column: usize },
    /// Whether a link had a match, which this table has stored.
    Mark { table: usize, link: usize },
    /// Whether there's a row of this table.
    Present(usize),
    /// Whether the row starts to count for others, or doesn't anymore. See [`Running::is_between`](crate::Running::is_between).
    Sign,
    /// The number of the row in a table that was stored.
    Row(usize),
    /// It's not read, because it's made from others.
    Calculated,
}

/// A value for each row that isn't only from the table that is scanned.
#[derive(Clone, Debug, PartialEq)]
pub struct JoinedColumn {
    pub value: JoinedValue,
    pub ty: ColumnType,
    pub nullable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JoinedValue {
    /// A column of a stored table, or the result if these functions are applied to its text, one after the other. `rows` is the
    /// position of the matching rows: a lookup, or the next one of these.
    Column { rows: usize, table: usize, column: usize, functions: Vec<TextFunction> },
    /// The row that matches in another table, which a stored table remembers.
    Match { rows: usize, table: usize, other: usize },
    /// How two columns with text compare, given their positions. See [`PipelineColumn::comparison`].
    Comparison(Comparison, [usize; 2]),
}

/// Makes a row with numbers for the key of each row. Two keys are the same if all of their numbers are, or their strings.
#[derive(Debug, Default)]
pub struct KeyRows {
    /// Leaves out rows where a part of the key is null, because these never have a match. Puts the others into the buffer
    /// if there can be such rows.
    pub pipeline: Pipeline,
    pub can_be_null: bool,
    /// Whether there's certainly no key if all of its columns are null. With `IS NOT DISTINCT FROM`, there is one.
    pub needs_values: bool,
    /// How many numbers a key has.
    pub width: usize,
    /// The numbers that are the first one of a string. The second one comes right after it.
    pub texts: Vec<usize>,
}

#[derive(Debug)]
pub enum Kind {
    Rows(Box<Select>),
    Totals(Box<Totals>),
    Groups(Box<Grouped>),
}

impl<P> Ways<P> {
    /// Something for each of them.
    pub fn each<'a, T>(&'a self, make: impl Fn(&'a P) -> T) -> Ways<T> {
        Ways { aggregate: make(&self.aggregate), aggregate_new: make(&self.aggregate_new), partition_rows: make(&self.partition_rows) }
    }

    fn named(&self) -> [(&'static str, &P); 3] {
        [("aggregate", &self.aggregate), ("aggregate, new", &self.aggregate_new), ("partition rows", &self.partition_rows)]
    }
}

impl Next {
    fn named(&self) -> Vec<(&'static str, &Pipeline)> {
        if let Next::Rows(ways) = self { ways.named().to_vec() } else { vec![] }
    }
}

impl Kind {
    pub fn output(&self) -> &Output {
        match self {
            Kind::Rows(select) => &select.output,
            Kind::Totals(totals) => &totals.output,
            Kind::Groups(grouped) => &grouped.output,
        }
    }
}

/// A pipeline over batches of the table.
#[derive(Debug)]
pub struct OverTable {
    /// Gets all rows of a batch.
    pub all: Pipeline,
    /// Only gets the rows that are left after [`Scan::filters`].
    pub left: Pipeline,
}

/// A query without groups or aggregates.
#[derive(Debug)]
pub struct Select {
    /// Makes the rows of the result or, if there's an order, rows to sort.
    pub rows: OverTable,
    pub output: Output,
}

/// A random sample of some values, for quantiles that are only approximate.
#[derive(Debug)]
pub struct Sample {
    /// Writes them down for rows that the runtime chooses, unless they're null. Floats have their [order](Expr::ordered).
    pub values: OverTable,
    /// Where the size of the sample goes. After that come its values with these ranks.
    pub field: usize,
    pub ranks: Vec<Rank>,
}

/// A query without groups.
///
/// The state of a worker is a 64-bit integer for each field in the layout of `output`. They all start at
/// 0. Two states are merged like two parts of a group, and the result of that is the only group.
#[derive(Debug)]
pub struct Totals {
    /// Each one calculates some of the fields.
    pub aggregates: Vec<OverTable>,
    /// Each one finds some of the largest and smallest texts. It gets the state as the only slot of a table.
    pub texts: Vec<OverTable>,
    /// The same for each [`Sketch`](crate::Sketch).
    pub sketches: Vec<OverTable>,
    pub samples: Vec<Sample>,
    /// The field that counts how many rows pass the filter, if there is one.
    pub passed: Option<usize>,
    /// The fields with the low and the high halves of a sum. In the end, whatever doesn't fit in 32 bits
    /// is moved from the first one to the second one.
    pub halves: Vec<[usize; 2]>,
    /// If nothing but the smallest and largest values of some columns is needed, these ones. Not if something can fail.
    pub extremes: Vec<ExtremeOfColumn>,
    /// From the only group to a row of the result.
    pub rows: Pipeline,
    /// If it's set, that's a row of this table instead.
    pub table: Option<Box<GroupTable<OverTable>>>,
    pub output: Output,
}

/// The smallest or largest value of a column.
#[derive(Clone, Debug)]
pub struct ExtremeOfColumn {
    /// The first row is the one with this value if all of them are sorted by this key. Null isn't a value here.
    pub key: FirstKey,
    /// The field with the best value so far.
    pub field: usize,
    /// If it's a number, the one that the field has the distance from, or 0 if it's not better than that or if there's none so far.
    pub start: i64,
    pub largest: bool,
}

/// A query with groups.
#[derive(Debug)]
pub struct Grouped {
    /// From batches of the table to each grouping of the first stage, which are the first ones.
    pub scan: Vec<Ways<OverTable>>,
    /// For quantiles and `string_agg`: more rows of groupings in later stages.
    pub sorted: Vec<SortedGroups>,
    /// In the order of their stages. Each of them only gets groups from earlier stages.
    pub groupings: Vec<Grouping>,
    /// If set, any groups are right as long as there are this many, so the query doesn't need all of the table.
    pub enough: Option<usize>,
    /// If only the first ones by their keys are needed.
    pub first: Option<FirstGroups>,
    /// If rows can go to groups by the codes of their keys before they get to the only grouping of the first stage.
    pub by_code: Option<ByCode>,
    /// If it's set, the groupings make rows of this table, and not of the result.
    pub table: Option<Box<GroupTable<OverTable>>>,
    pub output: Output,
}

/// Another way to group the rows of a table, for as long as the columns that the keys are about have codes for the same dictionaries: there's a place for each combination of codes, which
/// has the numbers of a group. In the end, these places are the rows of another table, which go to the usual grouping.
#[derive(Debug)]
pub struct ByCode {
    pub keys: Vec<KeyWithCodes>,
    /// Adds rows to the groups at their places. The layout has no keys.
    pub rows: OverTable,
    /// The columns of the other table that are fields of the places, with their numbers. All others are the entries of the dictionaries, and have the number of the column with the codes.
    pub states: Vec<(usize, Field)>,
    /// Reads the other table, and only takes places that have rows.
    pub scan: Scan,
    pub places: Ways<OverTable>,
}

/// How many columns can have codes at most.
pub const MOST_CODES: usize = 4;

#[derive(Clone, Copy, Debug)]
pub struct KeyWithCodes {
    /// In the table, and the type of its entries.
    pub number: usize,
    pub ty: ColumnType,
    /// The positions of the column and its codes in the scan.
    pub column: usize,
    pub codes: usize,
    /// Then its first place is for nulls, and each entry has the one after its code.
    pub nullable: bool,
}

/// How to find out which groups can still be among the first ones. All others may not have all of their rows, so they are left out by [`Step::KeepFirst`] once the last bound
/// is known.
#[derive(Debug)]
pub struct FirstGroups {
    pub needed: usize,
    /// Returns the first word of each group in a table of the first grouping. In [`Scan::with_bound`], rows are compared with these.
    pub words: Pipeline,
    /// Whether each of them is another group of the query. If they are only parts of these, they could all belong to the same one, unless their words are
    /// different.
    pub are_whole: bool,
    /// The column that the word starts with, if it's one.
    pub key: Option<FirstKey>,
}

/// Rows that are sorted by the keys of the groups, and then by something else. Only a single row of each group is left after that, which goes to another grouping.
#[derive(Debug)]
pub struct SortedGroups {
    /// Its number. It's not in the first stage.
    pub to: usize,
    pub rows: RowsToSort,
    /// How they are sorted. Without an order, all of them have the same value, and it doesn't matter which ones are left.
    pub output: Output,
    /// Which part of a row belongs to the group.
    pub group: KeyEnd,
    pub left: LeftOfGroup,
    /// The rows that are left, and adds them to the grouping.
    pub table: GroupTable<Ways<OverTable>>,
}

impl SortedGroups {
    pub fn rows_of_table(&self) -> Option<&OverTable> {
        if let RowsToSort::OfTable(rows) = &self.rows { Some(rows) } else { None }
    }
}

/// Where the rows come from that are sorted.
#[derive(Debug)]
pub enum RowsToSort {
    OfTable(OverTable),
    /// The complete groups of a grouping, by its number.
    OfGroups { from: usize, rows: Pipeline },
}

/// What's left of a group.
#[derive(Clone, Debug)]
pub enum LeftOfGroup {
    /// The row with the first of these ranks, and after it what the others stand for, one after the other. The first one is always about a value, and these numbers
    /// of a row are its value. If it's distinct, each value only counts once.
    Ranks { ranks: Vec<Rank>, is_distinct: bool, value: Range<usize> },
    /// The first row, with the texts of all rows in place of its own. That one is at this word.
    Text { at: usize, separator: ConstantText },
}

/// Complete groups as a table, whose columns are the keys and aggregates. Some functions of text need that, because they are calculated
/// for many strings at once, and make new ones. It's filtered like any other table, and `then` is what happens to the rows that are left.
#[derive(Debug)]
pub struct GroupTable<T> {
    pub scan: Scan,
    /// Where the columns that are needed are in a row, with their numbers in the table.
    pub columns: Vec<(usize, OutputColumn)>,
    /// The size of a row, in 64-bit integers.
    pub width: usize,
    /// Makes the rows of the result or, if there's an order, rows to sort. If another grouping comes after this, adds the rows to that.
    pub then: T,
}

/// Puts together the parts of each group that all threads have. Those of the same stage can work at the same time.
#[derive(Debug)]
pub struct Grouping {
    pub stage: usize,
    /// From a hash table or a partition to other partitions.
    pub partition_groups: Pipeline,
    /// From hash tables and partitions to another hash table. Only takes the groups of a single
    /// partition, and adds up those with the same key.
    pub merge: Pipeline,
    /// From groups that are complete to other groupings, with their numbers.
    pub next: Vec<(usize, Next)>,
    /// The first field of each [`Merge::Pieces`], and the separator of its texts. Once groups are complete, they need whole texts there.
    pub texts: Vec<(usize, ConstantText)>,
    /// From the same groups to rows of the result or, if there's an order, to rows to sort. Several pipelines return them several times.
    pub rows: Vec<Pipeline>,
    /// Whether there's always a group, also without any rows, because there are no keys.
    pub is_total: bool,
    /// Whether its groups are only there for other groupings that merge them. Then they don't have to be complete, and a thread can pass them on
    /// at any time.
    pub passes_on: bool,
    pub running: Option<RunningGroups>,
}

/// Groups with a number, which also need everything that's in those before them.
#[derive(Debug)]
pub struct RunningGroups {
    /// Adds a group to the only one of the table.
    pub add: Pipeline,
    /// The field with the number. The first one is 0, and every number has a group.
    pub number: usize,
    /// Whether it's those with a larger number that are before a group.
    pub descending: bool,
}

/// How complete groups are added to another grouping.
#[derive(Debug)]
pub enum Next {
    /// Each of them is a row.
    Rows(Ways<Pipeline>),
    /// The same, but as a table, whose rows this pipeline makes.
    Table(Pipeline, Box<GroupTable<Ways<OverTable>>>),
    /// There's only a single group, and all that it needs is how many they are. This is the field for that.
    Count { field: usize },
}

/// How rows are added to a grouping.
#[derive(Debug)]
pub struct Ways<P> {
    /// To a hash table.
    pub aggregate: P,
    /// The same, but faster if many rows start a new group.
    pub aggregate_new: P,
    /// Straight to partitions, as one group per row.
    pub partition_rows: P,
}

/// What the result looks like.
#[derive(Debug)]
pub struct Output {
    /// Whether making its rows can fail, or finding out which ones are needed.
    pub can_fail: bool,
    /// Not for the totals of a table, which are a single row.
    pub order: Option<Order>,
    /// How many rows to skip, and how many of the others to keep.
    pub offset: usize,
    pub limit: Option<usize>,
    /// Where each column is in a row.
    pub columns: Vec<OutputColumn>,
    /// The size of a row, in 64-bit integers.
    pub width: usize,
}

/// How rows are sorted.
///
/// Each one is a large unsigned number: its bits are first those of the keys, and then those of the other
/// columns that the result needs. So comparing two rows doesn't depend on the types of the keys, their
/// directions, or where nulls go. Every column only gets as many bits as its smallest and largest value
/// need, and a key that's also part of the result isn't stored twice.
///
/// Text doesn't fit into such a number. If it's a key, only its first bytes are part of it, and its strings have to be
/// compared where these are the same.
#[derive(Debug)]
pub struct Order {
    /// The size of a row, in 64-bit integers. The first one has the highest bits.
    pub words: usize,
    /// How many of the first bits belong to the keys. The order of rows where these are the same doesn't matter, unless
    /// there's text.
    pub key_bits: usize,
    /// The keys that are text, in order.
    pub texts: Vec<KeyText>,
    /// Where all strings of a row are, including those that aren't keys. Each one takes two words, see
    /// [`Bytes`](crate::Bytes), and starts at this one. In place of a null, there's an empty string.
    pub strings: Vec<usize>,
    /// Where a row has the address of an error, if there is one, see [`error_at`](crate::error_at). Otherwise, it's 0.
    pub errors: Vec<usize>,
    /// Whether the pipeline that makes the rows skips those that aren't within a bound. Only with a limit, and if
    /// it's small enough for a single thread to have many more rows.
    pub keeps_best: bool,
    /// If only the first rows of some groups are needed. The others can be left out at any time.
    pub first_of_each: Option<FirstOfGroups>,
    /// The same if only the best rows of each partition are needed for window functions.
    pub best_of_each: Option<BestOfGroups>,
    /// The first key that isn't the same for all rows, if it's a column.
    pub first: Option<FirstKey>,
    /// If the result has window functions. The output is then about these as well.
    pub windows: Option<Windows>,
    /// From sorted rows to rows of the result.
    pub output: Pipeline,
}

/// How window functions are calculated once the rows are sorted, by the partition and then the order. Every row of a part has a number, and
/// so do the groups that these belong to, see [`WindowState`](crate::WindowState).
///
/// ```text
///              records               kernels
/// sorted rows ─────────→ one for each ───────→ added up, up to each row ─┐
///      │                                                                 ├─ output of the order ─→ rows of the result
///      └─────────────────→ where groups start ───────────────────────────┘
/// ```
#[derive(Debug)]
pub struct Windows {
    /// Which rows belong together. First come the partitions that all others are in, and then what splits these further.
    pub levels: Vec<KeyEnd>,
    /// Makes a record for each row, with what aggregates keep of it. Nothing if they don't need any.
    pub records: Option<Pipeline>,
    pub fields: Vec<AddedUp>,
    /// Each of these makes a list of rows: those where a value isn't null.
    pub lists: Vec<Pipeline>,
    /// Ends of frames that depend on the values of the key, by the key.
    pub searched: Vec<Searched>,
    /// Frames that slide over the rows.
    pub slid: Vec<Slid>,
    /// How many rows before and after its own one a function needs at most, apart from the first one of the partition, and those with the same place. Everything else is a sum up to one of these rows.
    /// `None` if it can need any row.
    pub reach: Option<[usize; 2]>,
    /// Whether the rows have to stay in the order of the table, although no key says so. They can't go to disk then. See [`Plan::sort_by_place`](crate::Plan::sort_by_place).
    pub are_in_table_order: bool,
}

/// Finds ends of frames for each row, see [`search`](crate::search).
#[derive(Debug)]
pub struct Searched {
    /// Makes the rows for that.
    pub rows: Pipeline,
    /// For each end, whether rows with the limit itself are before it.
    pub is_after: Vec<bool>,
}

/// Finds something out about the frame of each row, from a record for each of its rows.
#[derive(Debug)]
pub struct Slid {
    /// Makes the two numbers of each frame, once everything was searched. If something in the middle is excluded, these are several parts, one after the other.
    pub frames: Vec<Pipeline>,
    pub records: Pipeline,
    pub of: OfFrame,
}

/// What there is for each frame in the end.
#[derive(Clone, Debug, PartialEq)]
pub enum OfFrame {
    /// Its records are merged like this, see [`slide`](crate::slide).
    Merged(Vec<Merge>),
    /// How many values it has, and those with these ranks. Without any values, that's 0. A record is a number, and whether it's there.
    Ranked(Vec<Rank>),
    /// How many different values it has. A record is a number or both of a text, and whether that's there.
    Different { is_text: bool },
}

impl OfFrame {
    /// How many numbers that is.
    pub fn size(&self) -> usize {
        match self {
            OfFrame::Merged(fields) => fields.len(),
            OfFrame::Ranked(ranks) => 1 + ranks.len(),
            OfFrame::Different { .. } => 1,
        }
    }
}

/// Groups of rows whose first keys are the same, and how many of the first rows are needed of each.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirstOfGroups {
    /// How many of the first bits of a row belong to these keys, and how many of the first keys that are text.
    pub bits: usize,
    pub texts: usize,
    pub rows: usize,
}

impl Order {
    /// The key with text that the first word ends with, if there is one.
    pub fn first_text(&self) -> Option<&KeyText> {
        self.texts.first().filter(|text| text.after == 1)
    }
}

/// A key that is text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyText {
    /// Its strings decide about rows where this many words are the same. The last one ends with the first bytes of the
    /// string, and other keys start after it.
    pub after: usize,
    /// Which word of a row its string starts at.
    pub at: usize,
    pub descending: bool,
}

/// The column that rows are sorted by first.
#[derive(Clone, Debug)]
pub struct FirstKey {
    /// Its number in the input of the sort.
    pub column: usize,
    /// Of the rows that pass the filter. Others can have values that don't fit into the bits.
    pub bounds: Bounds,
    /// The bits that it has in a row, from the first one on.
    pub pieces: Vec<Packed>,
    /// If it's text. The bounds and the pieces are about this many of its first bits then.
    pub text: Option<FirstText>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirstText {
    pub bits: u32,
    pub descending: bool,
}

impl FirstKey {
    /// The smallest and the largest first word of rows that pass the filter, given the smallest and largest value
    /// of some rows, and whether they can be null. `None` if no row can pass.
    pub fn first_words(&self, values: Option<(i64, i64)>, nullable: bool) -> Option<(u64, u64)> {
        let values = values.map(|(min, max)| (min.max(self.bounds.min), max.min(self.bounds.max))).filter(|(min, max)| min <= max);
        let ends = values.into_iter().flat_map(|(min, max)| [Some(min), Some(max)]).chain((nullable && self.bounds.nullable).then_some(None));
        ends.map(|value| self.words_of(value)).reduce(|(least, most), (a, b)| (least.min(a), most.max(b)))
    }

    /// The same for text: the first word of the smallest and of the largest row, and the string if it's known. Takes the
    /// smallest and largest string of some rows, as far as these are known, or `None` if there are only nulls.
    pub fn first_texts<'t>(&self, values: Option<[Option<&'t [u8]>; 2]>, nullable: bool) -> [(u64, Option<&'t [u8]>); 2] {
        let FirstText { bits, descending } = self.text.expect("it's text");
        let null = (nullable && self.bounds.nullable).then(|| (self.words_of(None).0, None));
        let Some([min, max]) = values else { return [null.unwrap_or((u64::MAX, None)); 2] };
        let start = |text: &'t [u8]| (self.words_of(Some(TextFunction::Prefix(bits).apply(text))).0, Some(text));
        let [least, most] = if descending { [max, min] } else { [min, max] };
        let ends = [least.map_or((0, None), start), most.map_or((u64::MAX, None), start)];
        // Null is before all strings, or after them.
        null.map_or(ends, |null| [if null.0 < ends[0].0 { null } else { ends[0] }, if null.0 > ends[1].0 { null } else { ends[1] }])
    }

    /// The first word of the rows that are better than those with this value, or `None` if there are none.
    pub fn better_than(&self, value: i64) -> Option<u64> {
        let (word, _) = self.words_of(Some(value));
        // If there's more of it in the next word, that decides.
        let is_whole = self.pieces.iter().all(|piece| piece.start + piece.bits <= 64);
        if is_whole { word.checked_sub(1) } else { Some(word) }
    }

    /// The same for rows with this value.
    fn words_of(&self, value: Option<i64>) -> (u64, u64) {
        let (mut word, mut others) = (0, u64::MAX);
        for piece in &self.pieces {
            let code = piece.code.encode(value);
            let shift = piece.shift(0);
            word |= if shift >= 0 { code << shift } else { code >> -shift };
            others = others.checked_shr(piece.bits as u32).unwrap_or(0);
        }
        (word, word | others)
    }
}

/// For a column that can be null, another number says whether there's a value (1) or not (0). Text takes two numbers,
/// starting at `value`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputColumn {
    pub ty: Type,
    pub value: usize,
    pub present: Option<usize>,
}

/// What happens to each piece of the input.
#[derive(Debug, Default)]
pub struct Pipeline {
    /// The columns of a batch, which steps refer to by position.
    pub columns: Vec<PipelineColumn>,
    /// How groups are stored. Empty if there are none.
    pub layout: Layout,
    /// The same for those that it makes, if they are other ones than those in its input.
    pub next: Option<Layout>,
    pub loops: Vec<Loop>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PipelineColumn {
    /// Its number in the table.
    pub number: usize,
    /// If it's text, this can be calculated while reading it, and takes the place of its values.
    pub function: Option<TextFunction>,
    /// If it's a function of another function, the position of that one. It's one of the columns as well, whose values are
    /// text.
    pub of: Option<usize>,
    /// If it's set, this isn't read, but whether a column with text compares like this to another one. The positions of both.
    pub comparison: Option<(Comparison, [usize; 2])>,
    /// If it's set, this isn't read, but made from other columns.
    pub made: Option<Arc<Made>>,
    /// If it's set, these are the codes of the column at this position, which whoever runs the pipeline puts there. See [`ByCode`].
    pub codes_of: Option<usize>,
    pub ty: ColumnType,
    pub nullable: bool,
}

/// Something that's made from several columns, for all rows of a batch at once.
#[derive(Debug)]
pub struct Made {
    /// What it is.
    pub expr: Expr,
    /// Appends the text of each row to its output, or what the function needs.
    pub pipeline: Pipeline,
    pub how: MadeOf,
    /// If it's about a single value of a list, whoever reads that can look it up without making the list.
    pub item: Option<ListItem>,
}

/// The value at a place of a list, or whether there's one that isn't null.
#[derive(Debug)]
pub struct ListItem {
    /// The position of the column with the list.
    pub list: usize,
    pub place: Expr,
    /// Returns the place in each row, and which rows have one. It never fails.
    pub places: Pipeline,
    pub is_has: bool,
}

#[derive(Debug)]
pub enum MadeOf {
    /// Text that's put together. The pipeline does all of it.
    Parts {
        /// The most bytes that a row can have, not counting those that come from other text.
        bytes: usize,
        /// For each part that comes from other text, the positions of the columns that it can be. It's only one of them in each row.
        texts: Vec<Vec<usize>>,
    },
    /// Its kernel runs after the pipeline.
    Function(RowFunction),
    /// A list with something calculated for each value of another one, which is what the pipeline returns.
    Values(Box<EachValue>),
    /// A value that's calculated from all values of a list, one after the other. The pipeline returns the list.
    Reduced(Box<ReduceList>),
}

impl MadeOf {
    /// If it's about each value of a list: how many numbers each row has, see [`EachValue::width`].
    pub fn width(&self) -> usize {
        match self {
            MadeOf::Values(of) => of.width,
            MadeOf::Reduced(of) => of.width,
            MadeOf::Parts { .. } | MadeOf::Function(_) => unreachable!("it isn't about the values of a list"),
        }
    }
}

/// How to calculate something for each value of a list. The values of all lists in a batch become a table for that, whose columns are as in [`Each`](crate::Each).
#[derive(Debug)]
pub struct EachValue {
    /// The type of the values, and the one of what's calculated from them.
    pub from: Type,
    pub to: Type,
    /// What the pipeline before this returns for each row: how many numbers there are, of which the first two are the list, and where the others are among them.
    pub width: usize,
    pub others: Vec<RowValue>,
    /// For each of the others, the type of its values if it's a list.
    pub lists: Vec<Option<Type>>,
    pub scan: Scan,
    /// Returns the new values, and which of them aren't null.
    pub values: Pipeline,
}

/// How to calculate a value from a list, step by step. In each step, the lists of a batch that have more values are the rows of a table, whose columns are as in
/// [`Reduce`](crate::Reduce).
#[derive(Debug)]
pub struct ReduceList {
    /// The type of the values, and the one of the result.
    pub from: Type,
    pub to: Type,
    /// As in [`EachValue`].
    pub width: usize,
    pub others: Vec<RowValue>,
    /// What it starts with, if that's not the first value.
    pub start: Option<RowValue>,
    pub scan: Scan,
    pub values: Pipeline,
}

/// Where a value of a row is among its numbers.
#[derive(Clone, Copy, Debug)]
pub struct RowValue {
    pub ty: ColumnType,
    /// Its number, or the first one of a text.
    pub at: usize,
    /// If it can be null, the number that's 1 if it isn't, and 0 otherwise.
    pub present: Option<usize>,
}

impl Made {
    pub fn can_fail(&self) -> bool {
        let of_values = |of: &EachValue| of.values.can_fail() || of.scan.filters.iter().any(Pipeline::can_fail) || of.scan.columns.iter().filter_map(|column| column.made.as_ref()).any(|made| made.can_fail());
        let of_function = match &self.how {
            MadeOf::Values(of) => of_values(of),
            MadeOf::Reduced(of) => of.start.is_none() || of.values.can_fail() || of.scan.columns.iter().filter_map(|column| column.made.as_ref()).any(|made| made.can_fail()),
            MadeOf::Function(function) => function.can_fail(),
            MadeOf::Parts { .. } => false,
        };
        self.pipeline.can_fail() || of_function
    }
}

impl PartialEq for Made {
    fn eq(&self, other: &Self) -> bool {
        self.expr == other.expr
    }
}

impl PipelineColumn {
    /// Something that isn't read from the table, so that only its type matters.
    pub fn plain(ty: ColumnType, nullable: bool) -> Self {
        PipelineColumn { number: 0, function: None, of: None, comparison: None, made: None, codes_of: None, ty, nullable }
    }

    /// The positions of the columns that this is calculated from. Empty if it's read, which includes functions of what's read.
    pub fn sources(&self, columns: &[PipelineColumn]) -> Vec<usize> {
        match (&self.made, self.comparison, self.of) {
            (Some(made), ..) => made.pipeline.reads().into_iter().collect(),
            (_, Some((_, sides)), _) => sides.to_vec(),
            (_, _, Some(of)) if columns[of].is_calculated(columns) => vec![of],
            _ => vec![],
        }
    }

    /// What its values are, if it's read. `None` if it's several values at once, because then nobody needs anything but columns with a single one of them.
    pub fn contents(&self, columns: &[PipelineColumn]) -> Option<Contents> {
        let of_function = |function: &TextFunction| match (function, self.of.map(|of| &columns[of].function)) {
            (TextFunction::JsonRecord(_), _) => None,
            (TextFunction::JsonEntry(entry), Some(Some(TextFunction::JsonRecord(record)))) => Some(TextFunction::Json(record.functions[*entry].clone()).contents()),
            _ => Some(function.contents()),
        };
        self.function.as_ref().map_or(Some(if self.ty == ColumnType::Text { Contents::Text } else { Contents::Number }), of_function)
    }

    /// Whether whoever reads the table has nothing to do with it.
    pub fn is_calculated(&self, columns: &[PipelineColumn]) -> bool {
        self.made.is_some() || self.comparison.is_some() || self.codes_of.is_some() || self.of.is_some_and(|of| columns[of].is_calculated(columns))
    }
}

/// How a group is laid out in memory, in hash tables as well as in partitions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// First the ones that make up the key. If there's text in it, the very first one is the hash of the whole key, so
    /// that others don't have to be compared, and nobody has to calculate it again.
    pub fields: Vec<Field>,
    pub keys: usize,
    /// The first field of each text, both in the key and in what's kept. The second one comes right after it, also in
    /// memory.
    pub texts: Vec<usize>,
    /// A field that is never 0. So a slot of only zeros is empty.
    pub marker: usize,
    /// In bytes, a multiple of the largest field.
    pub size: usize,
}

/// A number that's never null.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Field {
    pub offset: usize,
    pub ty: FieldType,
    pub merge: Merge,
}

/// What happens to a field when two parts of a group are merged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Merge {
    /// It's in the key, so it's the same in both.
    Same,
    Add,
    /// Takes the larger one, as unsigned numbers.
    Max,
    /// Adds them as 64-bit floats.
    AddFloats,
    /// Multiplies them as 64-bit floats. What's stored is how far their bits are from those of 1, so that 0 stands for that.
    MultiplyFloats,
    /// It's the address of a [`Sketch`](crate::Sketch). Once there's a result, it's the estimate instead.
    Sketch,
    /// Combines them bit by bit: a bit is set if it is in one of them, or in only one of them.
    Or,
    Xor,
    /// The first of three fields, which stay together: the two numbers of a text, of which the largest or smallest one is
    /// kept, and its room. That's 0 if there's no text yet, and otherwise 1, or the address of memory that belongs to
    /// this group, for copies of its text.
    Text { largest: bool },
    /// The first of three fields, which stay together: the [`Texts`](crate::pieces::Texts) of a group. Once a group is complete, the first two are the numbers of a
    /// single text, and the last one says whether there is one.
    Pieces,
    /// The other two.
    Rest,
    /// The first of four fields, which stay together: how many values there are, and for the sake of exact results, any number that is close
    /// to them, the sum of their distances from it, and the sum of the squares of these. The last three are 64-bit floats. See
    /// [`merge_spreads`].
    ///
    /// There can be more sums of powers, see [`Distances`]. For pairs of values, there are eight fields: how many pairs there are, then two such numbers, two sums,
    /// and three sums of products: of the first distance with itself, of both, and of the second one with itself.
    Spread(Distances),
    /// The other ones.
    OfSpread,
    /// The first of several fields, which stay together: the words of the best row, see [`IfBetter`](Step::IfBetter). It's 0 if there's none, and nothing else says
    /// how large it can be.
    Best,
    /// The first of the three fields of a text that belongs to that row. They are like those of [`Merge::Text`], only that the row decides. In place of a null,
    /// there's an empty text.
    BestText,
    /// All others.
    OfBest,
}

impl Merge {
    pub fn is_spread(self) -> bool {
        matches!(self, Merge::Spread(_))
    }

    /// How many fields stay together, starting with this one.
    pub fn fields(self) -> usize {
        match self {
            Merge::Text { .. } | Merge::Pieces | Merge::BestText => 3,
            Merge::Spread(kind) => kind.fields(),
            _ => 1,
        }
    }

    /// Whether it's a text whose group has room for it, which is the third number.
    pub fn has_room(self) -> bool {
        matches!(self, Merge::Text { .. } | Merge::BestText)
    }
}

/// Which products of distances are added up in a [`Merge::Spread`].
///
/// All distances are from a number that's close to the values, so what's lost by rounding doesn't depend on how far these are from 0. It doesn't have to be the
/// average, and any value of the group will do: of `n` values, none is more than `sqrt(n)` standard deviations away from the average. So even the fourth powers
/// only get about `n` times as large as their result needs, and adding up `n` numbers one after the other can cost as much anyway.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Distances {
    /// Their squares.
    Squares,
    /// Their second, third and fourth powers.
    Powers,
    /// Of pairs, the squares of both, and in between the products of both.
    Pairs,
}

impl Distances {
    /// How many values belong together.
    pub fn values(self) -> usize {
        if self == Distances::Pairs { 2 } else { 1 }
    }

    /// What's multiplied for each of these products. After the distances come the products before it, so for powers, 1 is the square. [`merge_spreads`] rounds in the same places.
    pub fn products(self) -> &'static [(usize, usize)] {
        match self {
            Distances::Squares => &[(0, 0)],
            Distances::Powers => &[(0, 0), (0, 1), (0, 2)],
            Distances::Pairs => &[(0, 0), (0, 1), (1, 1)],
        }
    }

    /// How many there are of a [`Merge::Spread`].
    pub fn fields(self) -> usize {
        1 + 2 * self.values() + self.products().len()
    }
}

/// Adds the second part of a [`Merge::Spread`] to the first one. Distances from different numbers can be converted exactly, up to rounding.
pub fn merge_spreads(kind: Distances, fields: &mut [i64], more: &[i64]) {
    let values = kind.values();
    let float = |numbers: &[i64], field: usize| f64::from_bits(numbers[field] as u64);
    let (mut distances, mut moved) = ([0.0; 2], [0.0; 2]);
    for value in 0..values {
        let start = if fields[0] == 0 { float(more, 1 + value) } else { float(fields, 1 + value) };
        distances[value] = if more[0] == 0 { start - start } else { float(more, 1 + value) - start };
        moved[value] = more[0] as f64 * distances[value];
        fields[1 + value] = start.to_bits() as i64;
    }
    // The sums of the distances and their products.
    let sum = |number: usize| float(more, 1 + values + number);
    // `(factors[0] + moved) * distance`, plus the next factor, times `distance`, and so on.
    let nested = |value: usize, factors: &[f64]| factors.iter().fold(moved[value], |sum, factor| (factor + sum) * distances[value]);
    let changes = match kind {
        Distances::Squares => vec![nested(0, &[2.0 * sum(0)])],
        // The powers of `d + m`, multiplied out: `d^3 + 3 m d^2 + 3 m^2 d + m^3`, and the same for the fourth. The first part is there already.
        Distances::Powers => vec![nested(0, &[2.0 * sum(0)]), nested(0, &[3.0 * sum(0), 3.0 * sum(1)]), nested(0, &[4.0 * sum(0), 6.0 * sum(1), 4.0 * sum(2)])],
        Distances::Pairs => vec![nested(0, &[2.0 * sum(0)]), sum(0) * distances[1] + (sum(1) + moved[1]) * distances[0], nested(1, &[2.0 * sum(1)])],
    };
    for (number, change) in changes.into_iter().enumerate() {
        let field = 1 + 2 * values + number;
        fields[field] = (float(fields, field) + float(more, field) + change).to_bits() as i64;
    }
    for value in 0..values {
        let field = 1 + values + value;
        fields[field] = (float(fields, field) + float(more, field) + moved[value]).to_bits() as i64;
    }
    fields[0] += more[0];
}

/// See [`Merge::MultiplyFloats`].
pub fn multiplied(product: i64, other: i64) -> i64 {
    let one = 1f64.to_bits() as i64;
    let [product, other] = [product, other].map(|bits| f64::from_bits(bits.wrapping_add(one) as u64));
    ((product * other).to_bits() as i64).wrapping_sub(one)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FieldType {
    Int32,
    Int64,
    Unsigned32,
}

impl FieldType {
    pub fn width(self) -> usize {
        if self == FieldType::Int64 { 8 } else { 4 }
    }
}

impl From<ColumnType> for FieldType {
    fn from(ty: ColumnType) -> Self {
        match ty {
            ColumnType::Int32 => FieldType::Int32,
            ColumnType::Int64 => FieldType::Int64,
            ColumnType::Text => unreachable!("text has two fields"),
        }
    }
}

/// Runs its steps, in order, for all rows of its input.
#[derive(Clone, Debug)]
pub struct Loop {
    pub input: Input,
    pub steps: Vec<Step>,
    /// What's known about each value, by its number. It only holds in rows that are still active when the
    /// value is calculated.
    pub bounds: Vec<Bounds>,
}

impl Loop {
    /// Whether it appends rows to partitions, which can have too little room for them. Then it [ends early](crate::GroupState::full), and goes on later.
    pub fn fills_partitions(&self) -> bool {
        matches!(self.steps.last(), Some(Step::Push { .. }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// The rows of a batch, several at once.
    Batch,
    /// The rows that an earlier loop put into the buffer, one at a time. If it was `filtered`, they
    /// have a row number, and otherwise they are all rows of the batch.
    Buffer { filtered: bool },
    /// Groups, one at a time: slots of a hash table, where empty ones are skipped, or groups in a
    /// partition, where there are none.
    Groups,
    /// Slots of a hash table, of which a good part is empty. The others are found first, so that the CPU doesn't have to guess
    /// which ones these are. Also counts them.
    Slots,
    /// Rows that another pipeline made, one at a time. The layout says where their numbers are.
    Rows,
    /// The same, but the output comes right after them in memory, and each new row is also a part of the input. It ends if there are no new ones, or if the
    /// output has no more room. See [`Series`](crate::Series).
    Queue,
    /// The same as [`Input::Rows`], but the input has pairs of a number and a pointer to the row.
    RowPointers,
    /// The same for rows that are next to each other in memory and have numbers, so that steps can also look at others.
    Numbered,
    /// The texts of groups that earlier loops have written down, because they still point into the batch.
    NewTexts,
}

impl Kind {
    /// See [`Scan::can_end_early`].
    pub fn can_end_early(&self) -> bool {
        match self {
            Kind::Rows(select) => select.output.order.is_none() && select.output.limit.is_some(),
            Kind::Groups(grouped) => grouped.enough.is_some(),
            Kind::Totals(_) => false,
        }
    }

    /// See [`Scan::best_first`].
    pub fn best_first(&self) -> Option<BestFirst> {
        match self {
            Kind::Rows(select) => {
                let output = &select.output;
                let order = output.order.as_ref().filter(|order| order.keeps_best && !output.can_fail)?;
                Some(BestFirst { keys: vec![order.first.clone()?], needed: output.limit?.saturating_add(output.offset), are_groups: false })
            }
            Kind::Groups(grouped) => grouped.first.as_ref().and_then(|first| Some(BestFirst { keys: vec![first.key.clone()?], needed: first.needed, are_groups: true })),
            Kind::Totals(totals) if !totals.extremes.is_empty() => Some(BestFirst { keys: totals.extremes.iter().map(|extreme| extreme.key.clone()).collect(), needed: 1, are_groups: false }),
            _ => None,
        }
    }
}

/// Where a value is in a row that can be sorted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Packed {
    pub code: Code,
    /// Its first bit, counted from the highest one of the first word.
    pub start: usize,
    pub bits: usize,
}

/// How a value becomes an unsigned number whose order is the one of a key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Code {
    /// `value - from`, or `from - value` if the order is descending. Null has its own number.
    Distance { from: i64, descending: bool, null: Option<u64> },
    /// Only whether it's null, as 1 or 0. For the rare case that the other one would need 65 bits.
    Null { last: bool },
}

impl Code {
    pub fn encode(self, value: Option<i64>) -> u64 {
        match (self, value) {
            (Code::Null { last }, value) => (value.is_some() != last) as u64,
            (Code::Distance { null, .. }, None) => null.expect("only some values can be null"),
            (Code::Distance { from, descending: false, .. }, Some(value)) => value.wrapping_sub(from) as u64,
            (Code::Distance { from, descending: true, .. }, Some(value)) => from.wrapping_sub(value) as u64,
        }
    }
}

/// A value that exists during one iteration of a loop, for each of its rows. It may be null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Value(pub usize);

/// Makes the query fail if a result isn't between two numbers. Not in rows that aren't active, or where the
/// result is null.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Check {
    pub min: i64,
    pub max: i64,
    /// Only where this is true. It's never null.
    pub when: Option<Value>,
}

/// A key with text of a row that may be good enough. See [`KeyText`].
#[derive(Clone, Copy, Debug)]
pub struct BestText {
    pub after: usize,
    pub text: [Value; 2],
    pub descending: bool,
}

#[derive(Clone, Debug)]
pub enum Step {
    /// Reads a column at the current rows. If it's text, `rest` says which of its two numbers.
    Column { out: Value, column: usize, rest: bool },
    Constant { out: Value, value: i64, ty: ColumnType },
    /// One of the two numbers of a string.
    Text { out: Value, text: ConstantText, rest: bool },
    /// Null in all rows.
    Null { out: Value },
    /// One of two values, which depends on whether the condition is true. That's never null. The other value doesn't have to be
    /// within its bounds.
    Select { out: Value, condition: Value, then: Value, otherwise: Value },
    /// The same value, but with other bounds.
    Assume { out: Value, value: Value },
    /// Null if either side is. Without a check, the result certainly fits, or it wraps around on purpose.
    Arithmetic { out: Value, op: Arithmetic, left: Value, right: Value, check: Option<Check> },
    /// The same value, if it passes the check.
    Limit { out: Value, value: Value, check: Check },
    /// The number without its sign, which certainly fits.
    Abs { out: Value, value: Value },
    /// How many of its 64 bits are 1.
    CountBits { out: Value, value: Value },
    /// See [`random_bits`](crate::random_bits).
    Random { out: Value, value: Value, key: i64 },
    /// With the bits of floats that are stored like this, and so is the result. Null if either side is.
    FloatArithmetic { out: Value, op: Arithmetic, left: Value, right: Value, ty: ColumnType },
    /// The same for a single float.
    OfFloat { out: Value, function: FloatFunction, value: Value, ty: ColumnType },
    /// See [`converted`](crate::converted). Fails if there's no such value, but only where `when` is true, if it's set.
    Convert { out: Value, value: Value, from: Type, to: Type, when: Option<Value> },
    /// The same value. Fails if the other one isn't 0, which is then the address of the error, but only where `when` is true, if it's set.
    Parsed { out: Value, value: Value, error: Value, when: Option<Value> },
    /// Of a date. The result certainly fits.
    OfDate { out: Value, function: DateFunction, value: Value },
    /// Null if either side is. Like all conditions, the result is 1 for true, and 0 for false.
    Compare { out: Value, op: Comparison, left: Value, right: Value },
    /// Whether the value is one of these. Null if it's null.
    OneOf { out: Value, value: Value, of: Arc<NumberSet> },
    /// How far the local time of a zone is from UTC, at a time in its unit. Null if that is.
    ZoneOffset { out: Value, value: Value, of: Arc<OffsetTable> },
    /// One of several constants, which the number picks. Null if that is, unless there's one for all other numbers.
    Lookup { out: Value, value: Value, of: Arc<NumberTable> },
    /// The same as comparing the [order](Step::FloatOrder) of two floats that are stored like this. If the right one is
    /// certainly not NaN, that's faster.
    CompareFloats { out: Value, op: Comparison, left: Value, right: Value, ty: ColumnType, right_can_be_nan: bool },
    /// Of two conditions. Null if it depends on one that is null.
    And { out: Value, left: Value, right: Value },
    Or { out: Value, left: Value, right: Value },
    Not { out: Value, value: Value },
    /// 1, or 0 if the value is null.
    Present { out: Value, value: Value },
    /// The value, or 0 if it's null.
    OrZero { out: Value, value: Value },
    /// From here on, only the rows are active for which this is true. Not if it's null.
    Keep(Value),
    /// The [`hash`](crate::hash::hash) of several values. Null counts as 0.
    Hash { out: Value, of: Vec<(Value, ColumnType)>, hashing: GroupHashing },
    /// The bits of a float that's stored like this, as a signed integer with the same order. See
    /// [`ExprKind::FloatOrder`](crate::ExprKind::FloatOrder).
    FloatOrder { out: Value, value: Value, ty: ColumnType },
    /// The opposite. See [`ExprKind::FromFloatOrder`](crate::ExprKind::FromFloatOrder).
    FromFloatOrder { out: Value, value: Value, ty: ColumnType },
    /// One word of a row that can be sorted, with the bits that these values have there.
    Pack { out: Value, word: usize, of: Vec<(Value, Packed)> },
    /// Skips rows that are larger than the bound, given their first words. Loops over a batch only look at
    /// one word. If there are keys with text, it also skips those that are as large as the bound. See [`GroupState::bound`](crate::GroupState::bound).
    KeepBest { words: Vec<Value>, texts: Vec<BestText> },
    /// Skips groups whose word is larger than [`GroupState::first`](crate::GroupState::first), before anything of theirs can fail. See [`FirstGroups`].
    KeepFirst(Value),

    // ---- Only in loops over a batch ----

    /// Counts the active rows.
    CountRows { slot: usize },
    /// Counts the active rows where none of the values is null.
    CountValues { values: Vec<Value>, slot: usize },
    /// Adds up the active values that aren't null.
    Sum { value: Value, slot: usize },
    /// The same for the bits of floats with 64 bits.
    SumFloats { value: Value, slot: usize },
    /// Multiplies floats with 64 bits, see [`Merge::MultiplyFloats`].
    MultiplyFloats { value: Value, slot: usize },
    /// Combines numbers bit by bit, see [`Merge::Or`].
    CombineBits { value: Value, slot: usize, is_xor: bool },
    /// What's in a slot before the batch.
    Slot { out: Value, slot: usize },
    /// The same for their low 32 bits, without a sign.
    SumLow { value: Value, slot: usize },
    /// The same for their high 32 bits, with their sign. Neither of the two can overflow.
    SumHigh { value: Value, slot: usize },
    /// Finds the largest or smallest active value that isn't null. The slot has its distance from `start`,
    /// which none of the values is beyond, as an unsigned number.
    Extreme { value: Value, slot: usize, start: i64, largest: bool },
    /// Puts the active rows into the buffer, together with their hash if they have one. Loops over single rows can do it
    /// as well, without a hash.
    Buffer { hash: Option<Value> },

    // ---- Only in loops over single rows ----

    /// A function of a string, given its two numbers. If the result is one as well, `rest` says which of its numbers. While a
    /// table is read, functions are columns instead.
    OfText { out: Value, function: TextFunction, text: [Value; 2], rest: bool },
    /// Puts together a string from several parts, and appends it to the output. If one of them is null, so is the string, unless that one is
    /// optional. This is only for the loops that make a column, see [`Made`].
    Concat { parts: Vec<TextPart> },
    /// The same for a [`RowFunction`], whose values were appended to the output: writes down that the result is null if this is 0.
    Valid(Value),
    /// The same for comparing two strings.
    CompareTexts { out: Value, op: Comparison, left: [Value; 2], right: [Value; 2] },

    /// The hash in the buffer.
    BufferedHash(Value),
    /// A number for the row that says where it comes in the table. Groups don't have any, so it's the same for all of them. See [`GroupState::place`](crate::GroupState::place). With `is_left`, it only gets
    /// some rows of the batch, see [`GroupState::left`](crate::GroupState::left).
    Place { out: Value, is_left: bool },
    /// A field of the current group in the input.
    Field { out: Value, field: usize },
    /// The low 32 bits without a sign.
    Low { out: Value, value: Value },
    /// The high 32 bits with their sign.
    High { out: Value, value: Value },
    /// Says which values are null, in a number that's never 0. The bit of the first one is 1, not 0.
    Tag { out: Value, of: Vec<Value> },
    /// The value, or null if the tag has this bit.
    Untag { out: Value, value: Value, tag: Value, bit: usize },
    /// The value, or null if `count` is 0.
    NullIfNone { out: Value, value: Value, count: Value },
    /// `(high << 32) + low`. Fails if that doesn't fit in 64 bits.
    Whole { out: Value, low: Value, high: Value },
    /// One of both numbers of a [large decimal](crate::large), which is stored like a text, with the same sum. Fails if that needs more than 12 bytes.
    Large { out: Value, low: Value, high: Value, is_rest: bool },
    /// The bits of a float: the sum, divided by `count` and by 10 for each digit of the scale. `high` is as
    /// in `Whole`, but there, everything fits.
    Average { out: Value, low: Value, high: Option<Value>, count: Value, scale: u8 },
    /// The bits of a float: `count` times the sum of some squares, minus the square of the sum of the numbers. It's exact up to that. Both
    /// sums are given like in `Average`.
    Spread { out: Value, count: Value, sum: (Value, Option<Value>), squares: (Value, Option<Value>) },
    /// Skips groups that belong to another partition than the one that is being merged.
    KeepPartition { hash: Value },
    /// Looks up the group with these key fields in the hash table, or adds it. `often_new` avoids a
    /// branch between the two, which is slower if the CPU could predict it.
    FindGroup { hash: Value, keys: Vec<Value>, often_new: bool },
    /// Adds to a field of the group that was found.
    Add { field: usize, value: Value },
    /// The same for the bits of floats with 64 bits.
    AddFloat { field: usize, value: Value },
    /// Makes such a field at least this large, as unsigned numbers.
    Raise { field: usize, value: Value },
    /// Merges the fields of a [`Merge::Spread`]. Without any sums, it's about a single value or pair, or none.
    MergeSpread { field: usize, count: Value, starts: Vec<Value>, sums: Vec<Value> },
    /// Multiplies a field, as in [`Merge::MultiplyFloats`]. The value is stored in the same way.
    MultiplyFloat { field: usize, value: Value },
    /// Adds the hash of a value to a [`Sketch`](crate::Sketch).
    Sketch { field: usize, hash: Value },
    /// See [`Merge::Or`].
    MergeBits { field: usize, value: Value, is_xor: bool },
    /// The same for the three fields of a [`Merge::Text`].
    RaiseText { field: usize, value: [Value; 3], largest: bool },
    /// Only goes on up to [`Step::EndIf`] if a row is better than the best one of the group that was found, whose words start at this field: if its words are larger.
    /// They are the first ones of the row, which have its keys. Each of these texts decides if the words before it are the same, and has a field as well. With
    /// `when`, nothing is better if that's 0.
    IfBetter { field: usize, words: Vec<Value>, texts: Vec<(usize, BestText)>, when: Option<Value> },
    /// Sets a field with a number. This and the next one are only between these two steps.
    Set { field: usize, value: Value },
    /// The same for the three fields of a [`Merge::BestText`].
    SetText { field: usize, value: [Value; 3] },
    EndIf,
    /// Appends a text to those of the group that was found, unless it's null, with the separator after it. The three fields of a [`Merge::Pieces`] start at this one.
    ///
    /// For all three of these: if it's an `item`, that's how `array_agg` collects a text, see [`items`](crate::lists::item). Then a null is a part of that as well.
    AppendText { field: usize, text: [Value; 2], separator: ConstantText, is_item: bool },
    /// The second field of a group that only has this text: a part of the text if it's short, the address of a new piece otherwise, or 0 if it's null.
    OnlyPiece { out: Value, text: [Value; 2], separator: ConstantText, is_item: bool },
    /// The first field, or the last one. They are 0 if it's long, or null.
    OnlyShort { out: Value, text: [Value; 2], is_last: bool, is_item: bool },
    /// The first or the second number of the text that `array_agg` collects for a number of this type. It's never null.
    Item { out: Value, value: Value, ty: ColumnType, is_second: bool },
    /// Merges the three fields of a part into those of the group that was found.
    MergePieces { field: usize, part: [Value; 3], separator: ConstantText },
    /// Without keys, there's only one group, in the first slot.
    OnlyGroup,
    /// Takes the group at a place: the first number, plus each other one times its [stride](crate::GroupState::strides).
    GroupAt { numbers: Vec<Value> },
    /// Copies a text to where it can stay, if there's room.
    CopyText,
    /// Appends a group with these fields to a partition.
    Push { hash: Value, fields: Vec<Value> },
    // ---- Only in loops over rows with numbers, see [`Windows`] ----

    /// The number of the current row.
    RowNumber(Value),
    /// The number of the group that it belongs to at a level.
    GroupNumber { out: Value, level: usize },
    /// One of the numbers of a group, see [`WindowState::groups`](crate::WindowState::groups). There are `size` of them at this level. The first
    /// one is where it starts, and the one after the last group starts after the last row.
    OfGroup { out: Value, level: usize, size: usize, group: Value, number: usize },
    /// A word of any row, like [`Step::Field`].
    FieldOf { out: Value, row: Value, field: usize },
    /// A number in the record of any row, which has `size` of them. The one before the first row, which is -1, only has zeros.
    Recorded { out: Value, row: Value, size: usize, field: usize },
    /// The number of a row in one of the lists. The one after the last row in there is larger than any other.
    Listed { out: Value, list: usize, number: Value },
    /// What was found for the current row, see [`Windows::searched`]. There are `size` ends in this search.
    Found { out: Value, search: usize, size: usize, end: usize },
    /// A number in the merged record of the current row's frame, see [`Windows::slid`].
    Merged { out: Value, slid: usize, size: usize, field: usize },

    /// The larger one of two numbers that aren't null, or the smaller one.
    Larger { out: Value, left: Value, right: Value },
    Smaller { out: Value, left: Value, right: Value },
    /// The value that was packed into a row, given all words of the row.
    Unpack { out: Value, words: Vec<Value>, packed: Packed },
    /// Appends a row to the result, or to the rows to sort.
    Output { cells: Vec<Value> },
}

/// A part of a string that's put together.
#[derive(Clone, Debug)]
pub enum TextPart {
    Constant(ConstantText),
    /// The two numbers of a string.
    Text([Value; 2]),
    /// Anything else, which looks as it does in a result. If it's `optional`, null is an empty string.
    Number { value: Value, ty: Type, optional: bool },
    /// See [`ExprKind::InForm`](crate::ExprKind::InForm).
    InForm { value: Value, form: NumberForm },
}

/// Whether a number has no sign and at most this many digits. Then it always takes the same number of bytes in a text, even if its bounds are wrong.
pub fn has_only_digits(bounds: Bounds, digits: u8) -> bool {
    bounds.min >= 0 && bounds.max < 10i64.pow(digits as u32)
}

impl TextPart {
    /// The value that makes the whole string null if it's null.
    pub fn required(&self) -> Option<Value> {
        match self {
            TextPart::Text([value, _]) | TextPart::Number { value, optional: false, .. } | TextPart::InForm { value, .. } => Some(*value),
            TextPart::Constant(_) | TextPart::Number { .. } => None,
        }
    }

    fn uses(&self) -> Vec<Value> {
        match self {
            TextPart::Constant(_) => vec![],
            TextPart::Text(text) => text.to_vec(),
            TextPart::Number { value, .. } | TextPart::InForm { value, .. } => vec![*value],
        }
    }
}

impl Packed {
    /// The words of a row that have some of its bits.
    pub fn words(&self) -> std::ops::Range<usize> {
        self.start / 64..(self.start + self.bits).div_ceil(64)
    }

    /// How far its last bit is from the last one of a word. Negative if it's in the next word.
    pub fn shift(&self, word: usize) -> isize {
        (64 * (word + 1)) as isize - (self.start + self.bits) as isize
    }
}

impl Pipeline {
    /// How the groups that it makes are stored.
    pub fn made(&self) -> &Layout {
        self.next.as_ref().unwrap_or(&self.layout)
    }

    /// Whether it can end with an error, which depends on the data.
    pub fn can_fail(&self) -> bool {
        self.loops.iter().flat_map(|l| &l.steps).any(|step| step.can_fail())
    }

    /// The positions of the columns that it reads.
    pub fn reads(&self) -> BTreeSet<usize> {
        let steps = self.loops.iter().flat_map(|l| &l.steps);
        steps.filter_map(|step| if let Step::Column { column, .. } = step { Some(*column) } else { None }).collect()
    }
}

impl Step {
    /// Lists all steps, so that this isn't forgotten for new ones.
    pub fn can_fail(&self) -> bool {
        match self {
            Step::Whole { .. } | Step::Large { .. } | Step::Limit { .. } => true,
            Step::Arithmetic { check, .. } => check.is_some(),
            Step::Convert { from, to, .. } => conversion_can_fail(*from, *to),
            Step::Parsed { .. } => true,
            Step::FloatArithmetic { .. } | Step::CompareFloats { .. } | Step::SumFloats { .. } | Step::MultiplyFloats { .. } | Step::AddFloat { .. } | Step::MultiplyFloat { .. } => false,
            Step::Abs { .. } | Step::CountBits { .. } | Step::Random { .. } | Step::OfFloat { .. } | Step::Slot { .. } | Step::Spread { .. } | Step::MergeSpread { .. } => false,
            Step::Column { .. } | Step::Constant { .. } | Step::BufferedHash(_) | Step::Place { .. } | Step::Field { .. } | Step::Unpack { .. } => false,
            Step::Text { .. } | Step::Null { .. } | Step::Select { .. } => false,
            Step::Assume { .. } | Step::OfDate { .. } | Step::Compare { .. } | Step::OneOf { .. } | Step::ZoneOffset { .. } | Step::Lookup { .. } | Step::And { .. } | Step::Or { .. } | Step::Not { .. } => false,
            Step::Hash { .. } | Step::FloatOrder { .. } | Step::FromFloatOrder { .. } | Step::Pack { .. } | Step::Average { .. } => false,
            Step::Present { .. } | Step::OrZero { .. } | Step::Low { .. } | Step::High { .. } => false,
            Step::Tag { .. } | Step::Untag { .. } | Step::NullIfNone { .. } => false,
            Step::Keep(_) | Step::KeepBest { .. } | Step::KeepFirst(_) | Step::KeepPartition { .. } => false,
            Step::CountRows { .. } | Step::CountValues { .. } | Step::Extreme { .. } | Step::FindGroup { .. } => false,
            // Their totals are only put together at the end, in `Whole`.
            Step::Sum { .. } | Step::SumLow { .. } | Step::SumHigh { .. } | Step::CombineBits { .. } | Step::Add { .. } | Step::Raise { .. } | Step::MergeBits { .. } | Step::Sketch { .. } => false,
            Step::RaiseText { .. } | Step::OnlyGroup | Step::GroupAt { .. } | Step::CopyText => false,
            Step::IfBetter { .. } | Step::Set { .. } | Step::SetText { .. } | Step::EndIf => false,
            Step::AppendText { .. } | Step::OnlyPiece { .. } | Step::OnlyShort { .. } | Step::Item { .. } | Step::MergePieces { .. } => false,
            Step::Buffer { .. } | Step::Push { .. } | Step::Output { .. } => false,
            Step::OfText { .. } | Step::Concat { .. } | Step::Valid(_) | Step::CompareTexts { .. } => false,
            Step::RowNumber(_) | Step::GroupNumber { .. } | Step::OfGroup { .. } => false,
            Step::FieldOf { .. } | Step::Recorded { .. } | Step::Listed { .. } | Step::Found { .. } | Step::Merged { .. } | Step::Larger { .. } | Step::Smaller { .. } => false,
        }
    }

    /// The value that it makes, if there is one.
    pub fn out(&self) -> Option<Value> {
        match self {
            Step::Column { out, .. }
            | Step::Constant { out, .. }
            | Step::Text { out, .. }
            | Step::Null { out }
            | Step::Select { out, .. }
            | Step::Assume { out, .. }
            | Step::Arithmetic { out, .. }
            | Step::Limit { out, .. }
            | Step::Abs { out, .. }
            | Step::CountBits { out, .. }
            | Step::Random { out, .. }
            | Step::FloatArithmetic { out, .. }
            | Step::OfFloat { out, .. }
            | Step::Convert { out, .. }
            | Step::Parsed { out, .. }
            | Step::Slot { out, .. }
            | Step::Spread { out, .. }
            | Step::OfDate { out, .. }
            | Step::CompareFloats { out, .. }
            | Step::Compare { out, .. }
            | Step::OneOf { out, .. }
            | Step::Lookup { out, .. }
            | Step::ZoneOffset { out, .. }
            | Step::And { out, .. }
            | Step::Or { out, .. }
            | Step::Not { out, .. }
            | Step::Present { out, .. }
            | Step::OrZero { out, .. }
            | Step::Hash { out, .. }
            | Step::BufferedHash(out)
            | Step::Place { out, .. }
            | Step::OnlyPiece { out, .. }
            | Step::OnlyShort { out, .. }
            | Step::Item { out, .. }
            | Step::RowNumber(out)
            | Step::GroupNumber { out, .. }
            | Step::OfGroup { out, .. }
            | Step::FieldOf { out, .. }
            | Step::Recorded { out, .. }
            | Step::Listed { out, .. }
            | Step::Found { out, .. }
            | Step::Merged { out, .. }
            | Step::Larger { out, .. }
            | Step::Smaller { out, .. }
            | Step::Field { out, .. }
            | Step::Low { out, .. }
            | Step::High { out, .. }
            | Step::Tag { out, .. }
            | Step::Untag { out, .. }
            | Step::NullIfNone { out, .. }
            | Step::Whole { out, .. }
            | Step::Large { out, .. }
            | Step::Average { out, .. }
            | Step::FloatOrder { out, .. }
            | Step::FromFloatOrder { out, .. }
            | Step::Pack { out, .. }
            | Step::Unpack { out, .. }
            | Step::OfText { out, .. }
            | Step::CompareTexts { out, .. } => Some(*out),
            _ => None,
        }
    }

    /// The values that it reads.
    pub fn uses(&self) -> Vec<Value> {
        match self {
            Step::Column { .. } | Step::Constant { .. } | Step::CountRows { .. } | Step::BufferedHash(_) | Step::Place { .. } | Step::Field { .. } => vec![],
            Step::OnlyGroup | Step::CopyText | Step::Text { .. } | Step::Null { .. } => vec![],
            Step::GroupAt { numbers } => numbers.clone(),
            Step::Select { condition, then, otherwise, .. } => vec![*condition, *then, *otherwise],
            Step::Arithmetic { left, right, check, .. } => [*left, *right].into_iter().chain(check.and_then(|c| c.when)).collect(),
            Step::Limit { value, check, .. } => [*value].into_iter().chain(check.when).collect(),
            Step::FloatArithmetic { left, right, .. } | Step::CompareFloats { left, right, .. } => vec![*left, *right],
            Step::Convert { value, when, .. } => [*value].into_iter().chain(*when).collect(),
            Step::Parsed { value, error, when, .. } => [*value, *error].into_iter().chain(*when).collect(),
            Step::SumFloats { value, .. } | Step::MultiplyFloats { value, .. } | Step::CombineBits { value, .. } | Step::AddFloat { value, .. } | Step::MultiplyFloat { value, .. } | Step::MergeBits { value, .. } | Step::Sketch { hash: value, .. } => vec![*value],
            Step::Slot { .. } => vec![],
            Step::Spread { count, sum, squares, .. } => [*count, sum.0, squares.0].into_iter().chain(sum.1).chain(squares.1).collect(),
            Step::MergeSpread { count, starts, sums, .. } => [count].into_iter().chain(starts).chain(sums).copied().collect(),
            Step::Compare { left, right, .. } | Step::And { left, right, .. } | Step::Or { left, right, .. } => vec![*left, *right],
            Step::Hash { of, .. } => of.iter().map(|(value, _)| *value).collect(),
            Step::Keep(value) | Step::KeepFirst(value) | Step::Valid(value) | Step::Sum { value, .. } | Step::SumLow { value, .. } | Step::SumHigh { value, .. } => vec![*value],
            Step::CountValues { values, .. } => values.clone(),
            Step::Extreme { value, .. } | Step::Abs { value, .. } | Step::CountBits { value, .. } | Step::Random { value, .. } | Step::OfFloat { value, .. } => vec![*value],
            Step::Assume { value, .. } | Step::OneOf { value, .. } | Step::Lookup { value, .. } | Step::ZoneOffset { value, .. } | Step::OfDate { value, .. } | Step::Not { value, .. } | Step::Raise { value, .. } => vec![*value],
            Step::FloatOrder { value, .. } | Step::FromFloatOrder { value, .. } => vec![*value],
            Step::Present { value, .. } | Step::OrZero { value, .. } => vec![*value],
            Step::Low { value, .. } | Step::High { value, .. } | Step::Add { value, .. } | Step::Item { value, .. } => vec![*value],
            Step::RaiseText { value, .. } | Step::SetText { value, .. } => value.to_vec(),
            Step::IfBetter { words, texts, when, .. } => words.iter().copied().chain(texts.iter().flat_map(|(_, best)| best.text)).chain(*when).collect(),
            Step::Set { value, .. } => vec![*value],
            Step::EndIf => vec![],
            Step::AppendText { text, .. } | Step::OnlyPiece { text, .. } | Step::OnlyShort { text, .. } => text.to_vec(),
            Step::MergePieces { part, .. } => part.to_vec(),
            Step::Buffer { hash } => hash.iter().copied().collect(),
            Step::KeepPartition { hash } => vec![*hash],
            Step::Pack { of, .. } => of.iter().map(|(value, _)| *value).collect(),
            Step::Unpack { words, .. } => words.clone(),
            Step::KeepBest { words, texts } => words.iter().copied().chain(texts.iter().flat_map(|text| text.text)).collect(),
            Step::Tag { of, .. } => of.clone(),
            Step::Untag { value, tag, .. } => vec![*value, *tag],
            Step::NullIfNone { value, count, .. } => vec![*value, *count],
            Step::Whole { low, high, .. } | Step::Large { low, high, .. } => vec![*low, *high],
            Step::Average { low, high, count, .. } => [*low, *count].into_iter().chain(*high).collect(),
            Step::FindGroup { hash, keys: values, .. } | Step::Push { hash, fields: values } => [&[*hash], &values[..]].concat(),
            Step::Output { cells } => cells.clone(),
            Step::RowNumber(_) | Step::GroupNumber { .. } | Step::Found { .. } | Step::Merged { .. } => vec![],
            Step::OfGroup { group, .. } => vec![*group],
            Step::FieldOf { row, .. } | Step::Recorded { row, .. } | Step::Listed { number: row, .. } => vec![*row],
            Step::Larger { left, right, .. } | Step::Smaller { left, right, .. } => vec![*left, *right],
            Step::OfText { text, .. } => text.to_vec(),
            Step::Concat { parts } => parts.iter().flat_map(TextPart::uses).collect(),
            Step::CompareTexts { left, right, .. } => [*left, *right].concat(),
        }
    }
}

// ---- All pipelines ----

impl Pipelines {
    /// The strings in the code that a value can have the address of. They can be others than those of the query, because expressions get simpler. A result has to
    /// keep them.
    pub fn constant_texts(&self) -> Vec<ConstantText> {
        let steps = self.all().into_iter().flat_map(|pipeline| &pipeline.loops).flat_map(|l| &l.steps);
        let texts = |step: &'_ Step| match step {
            Step::Text { text, .. } => vec![text.clone()],
            Step::Lookup { of, .. } => of.texts().to_vec(),
            _ => vec![],
        };
        steps.flat_map(texts).collect()
    }

    /// All that can make a value.
    fn all(&self) -> Vec<&Pipeline> {
        let of_kind = match &self.kind {
            Kind::Rows(select) => [select.rows.both().to_vec(), select.output.all()].concat(),
            Kind::Totals(totals) => {
                let over_table = totals.aggregates.iter().chain(&totals.texts).chain(&totals.sketches).chain(totals.samples.iter().map(|sample| &sample.values)).flat_map(OverTable::both).collect();
                let of_table = totals.table.iter().flat_map(|table| [table.scan.all(), table.then.both().to_vec()].concat()).collect();
                [over_table, vec![&totals.rows], of_table, totals.output.all()].concat()
            }
            Kind::Groups(grouped) => {
                let over_table = grouped.scan.iter().flat_map(Ways::named).flat_map(|(_, rows)| rows.both()).collect();
                let sorted = grouped.sorted.iter().flat_map(|sorted| {
                    let rows = match &sorted.rows {
                        RowsToSort::OfTable(rows) => rows.both().to_vec(),
                        RowsToSort::OfGroups { rows, .. } => vec![rows],
                    };
                    [rows, sorted.output.all(), sorted.table.all_ways()].concat()
                });
                let groupings = grouped.groupings.iter().flat_map(|grouping| {
                    let next = grouping.next.iter().flat_map(|(_, next)| match next {
                        Next::Rows(ways) => ways.named().map(|(_, pipeline)| pipeline).to_vec(),
                        Next::Table(rows, table) => [vec![rows], table.all_ways()].concat(),
                        Next::Count { .. } => vec![],
                    });
                    [&grouping.partition_groups, &grouping.merge].into_iter().chain(next).chain(&grouping.rows).chain(grouping.running.iter().map(|running| &running.add))
                });
                let of_table = grouped.table.iter().flat_map(|table| [table.scan.all(), table.then.both().to_vec()].concat()).collect();
                [over_table, sorted.collect(), groupings.collect(), of_table, grouped.output.all()].concat()
            }
        };
        [self.scan.all(), of_kind].concat()
    }
}

impl Scan {
    fn all(&self) -> Vec<&Pipeline> {
        let made = self.columns.iter().filter_map(|column| column.made.as_ref()).flat_map(|made| {
            let of_values = match &made.how {
                MadeOf::Values(of) => [of.scan.all(), vec![&of.values]].concat(),
                MadeOf::Reduced(of) => [of.scan.all(), vec![&of.values]].concat(),
                _ => vec![],
            };
            [vec![&made.pipeline], of_values].concat()
        });
        self.filters.iter().chain(made).collect()
    }
}

impl OverTable {
    fn both(&self) -> [&Pipeline; 2] {
        [&self.all, &self.left]
    }
}

impl GroupTable<Ways<OverTable>> {
    fn all_ways(&self) -> Vec<&Pipeline> {
        [self.scan.all(), self.then.named().into_iter().flat_map(|(_, rows)| rows.both()).collect()].concat()
    }
}

impl Output {
    fn all(&self) -> Vec<&Pipeline> {
        let Some(Order { output, windows, .. }) = &self.order else { return vec![] };
        let of_windows = windows.iter().flat_map(|windows| {
            let slid = windows.slid.iter().flat_map(|slid| slid.frames.iter().chain([&slid.records]));
            windows.records.iter().chain(&windows.lists).chain(windows.searched.iter().map(|searched| &searched.rows)).chain(slid)
        });
        [output].into_iter().chain(of_windows).collect()
    }
}

// ---- Printing ----

impl fmt::Display for Pipelines {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (over_table, others, output): (Vec<_>, Vec<_>, _) = match &self.kind {
            Kind::Rows(select) => (vec![("rows", &select.rows)], vec![], &select.output),
            Kind::Totals(t) => {
                let texts = t.texts.iter().map(|a| ("aggregate text", a));
                (t.aggregates.iter().map(|a| ("aggregate", a)).chain(texts).collect(), vec![("rows", &t.rows)], &t.output)
            }
            Kind::Groups(g) => {
                let groupings = g.groupings.iter().flat_map(|grouping| {
                    let own = [("partition groups", &grouping.partition_groups), ("merge", &grouping.merge)];
                    own.into_iter().chain(grouping.next.iter().flat_map(|(_, next)| next.named())).chain(grouping.rows.iter().map(|rows| ("rows", rows)))
                });
                let to_sort = g.sorted.iter().filter_map(SortedGroups::rows_of_table).map(|rows| ("rows to sort", rows));
                let groups_to_sort = g.sorted.iter().filter_map(|sorted| if let RowsToSort::OfGroups { rows, .. } = &sorted.rows { Some(("groups to sort", rows)) } else { None });
                (g.scan.iter().flat_map(Ways::named).chain(to_sort).collect(), groupings.chain(groups_to_sort).collect(), &g.output)
            }
        };
        self.scan.filters.iter().try_for_each(|filter| write!(f, "filter:\n{filter}"))?;
        for (name, OverTable { all, left }) in over_table {
            write!(f, "{name}:\n{all}")?;
            if !self.scan.filters.is_empty() {
                write!(f, "{name}, after filters:\n{left}")?;
            }
        }
        let sorted = output.order.as_ref().map(|order| ("rows, sorted", &order.output));
        others.into_iter().chain(sorted).try_for_each(|(name, pipeline)| write!(f, "{name}:\n{pipeline}"))
    }
}

impl fmt::Display for Pipeline {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for l in &self.loops {
            match l.input {
                Input::Batch => writeln!(f, "loop over batch")?,
                Input::Buffer { filtered: true } => writeln!(f, "loop over buffered rows")?,
                Input::Buffer { filtered: false } => writeln!(f, "loop over rows")?,
                Input::Groups | Input::Slots => writeln!(f, "loop over groups")?,
                Input::Rows | Input::RowPointers | Input::Numbered => writeln!(f, "loop over sorted rows")?,
                Input::Queue => writeln!(f, "loop over rows and the ones that it makes")?,
                Input::NewTexts => writeln!(f, "loop over new texts")?,
            }
            l.steps.iter().try_for_each(|step| writeln!(f, "  {step}"))?;
        }
        Ok(())
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

impl fmt::Display for Packed {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}+{} ({:?})", self.start, self.bits, self.code)
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, ", from {} to {}", self.min, self.max)?;
        self.when.map_or(Ok(()), |when| write!(f, " if {when}"))
    }
}

fn as_item(is_item: bool) -> &'static str {
    if is_item { "item " } else { "" }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let list = |values: &[Value]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(", ");
        match self {
            Step::Column { out, column, rest: false } => write!(f, "{out} = column {column}"),
            Step::Column { out, column, rest: true } => write!(f, "{out} = rest of column {column}"),
            Step::Constant { out, value, ty } => write!(f, "{out} = {value} as {ty:?}"),
            Step::Text { out, text, rest: false } => write!(f, "{out} = {text:?}"),
            Step::Text { out, text, rest: true } => write!(f, "{out} = rest of {text:?}"),
            Step::Null { out } => write!(f, "{out} = null"),
            Step::Select { out, condition, then, otherwise } => write!(f, "{out} = {then} if {condition}, else {otherwise}"),
            Step::Assume { out, value } => write!(f, "{out} = {value}, with other bounds"),
            Step::Arithmetic { out, op, left, right, check: None } => write!(f, "{out} = {left} {op:?} {right}"),
            Step::Arithmetic { out, op, left, right, check: Some(check) } => write!(f, "{out} = {left} {op:?} {right}{check}"),
            Step::Limit { out, value, check } => write!(f, "{out} = {value}{check}"),
            Step::FloatArithmetic { out, op, left, right, ty } => write!(f, "{out} = {left} {op:?} {right} as floats in {ty:?}"),
            Step::Abs { out, value } => write!(f, "{out} = {value} without its sign"),
            Step::CountBits { out, value } => write!(f, "{out} = bits of {value}"),
            Step::Random { out, value, key } => write!(f, "{out} = random bits for {value} with key {key}"),
            Step::OfFloat { out, function, value, ty } => write!(f, "{out} = {function:?} of {value} as float in {ty:?}"),
            Step::Convert { out, value, from, to, when } => {
                write!(f, "{out} = {value} from {from} to {to}")?;
                when.map_or(Ok(()), |when| write!(f, ", can only fail if {when}"))
            }
            Step::Parsed { out, value, error, when } => {
                write!(f, "{out} = {value}, unless there is the error {error}")?;
                when.map_or(Ok(()), |when| write!(f, ", which only matters if {when}"))
            }
            Step::OfDate { out, function, value } => write!(f, "{out} = {function:?} of {value}"),
            Step::CompareFloats { out, op, left, right, ty, .. } => write!(f, "{out} = {left} {op:?} {right} as floats in {ty:?}"),
            Step::Compare { out, op, left, right } => write!(f, "{out} = {left} {op:?} {right}"),
            Step::OneOf { out, value, of } => write!(f, "{out} = {value} is one of {of:?}"),
            Step::Lookup { out, value, of } => write!(f, "{out} = {value} in {of:?}"),
            Step::ZoneOffset { out, value, of } => write!(f, "{out} = offset at {value} in {of:?}"),
            Step::And { out, left, right } => write!(f, "{out} = {left} and {right}"),
            Step::Or { out, left, right } => write!(f, "{out} = {left} or {right}"),
            Step::Not { out, value } => write!(f, "{out} = not {value}"),
            Step::Keep(value) => write!(f, "keep {value}"),
            Step::Hash { out, .. } => write!(f, "{out} = hash of {}", list(&self.uses())),
            Step::CountRows { slot } => write!(f, "slot {slot} += 1"),
            Step::CountValues { values, slot } => write!(f, "slot {slot} += 1 if not null: {}", list(values)),
            Step::Sum { value, slot } => write!(f, "slot {slot} += {value}"),
            Step::SumFloats { value, slot } => write!(f, "slot {slot} += {value} as floats"),
            Step::MultiplyFloats { value, slot } => write!(f, "slot {slot} *= {value} as floats"),
            Step::CombineBits { value, slot, is_xor } => write!(f, "slot {slot} {}= {value}", if *is_xor { "^" } else { "|" }),
            Step::Slot { out, slot } => write!(f, "{out} = slot {slot}"),
            Step::Spread { out, count, sum, squares } => write!(f, "{out} = {count} * {squares:?} - {sum:?}^2"),
            Step::MergeSpread { field, count, starts, sums } => write!(f, "group.{field} merges {count} values close to {starts:?} with {sums:?}"),
            Step::SumLow { value, slot } => write!(f, "slot {slot} += low half of {value}"),
            Step::SumHigh { value, slot } => write!(f, "slot {slot} += high half of {value}"),
            Step::Extreme { value, slot, start, largest: true } => write!(f, "slot {slot} = largest {value}, from {start}"),
            Step::Extreme { value, slot, start, largest: false } => write!(f, "slot {slot} = smallest {value}, from {start}"),
            Step::Buffer { hash: Some(hash) } => write!(f, "append row and {hash} to buffer"),
            Step::Buffer { hash: None } => write!(f, "append row to buffer"),
            Step::Pack { out, word, of } => {
                let parts = of.iter().map(|(value, packed)| format!("{value} at {packed}")).collect::<Vec<_>>().join(", ");
                write!(f, "{out} = word {word} with {parts}")
            }
            Step::KeepBest { .. } => write!(f, "keep if {} is within bound", list(&self.uses())),
            Step::KeepFirst(word) => write!(f, "keep if {word} is among the first groups"),
            Step::Unpack { out, words, packed } => write!(f, "{out} = {packed} of {}", list(words)),
            Step::BufferedHash(out) => write!(f, "{out} = buffered hash"),
            Step::Place { out, .. } => write!(f, "{out} = place in the table"),
            Step::Field { out, field } => write!(f, "{out} = field {field}"),
            Step::Present { out, value } => write!(f, "{out} = 1 if {value} is not null, else 0"),
            Step::OrZero { out, value } => write!(f, "{out} = {value}, or 0 if null"),
            Step::Low { out, value } => write!(f, "{out} = low half of {value}"),
            Step::High { out, value } => write!(f, "{out} = high half of {value}"),
            Step::Tag { out, of } => write!(f, "{out} = which are null of {}", list(of)),
            Step::Untag { out, value, tag, bit } => write!(f, "{out} = {value}, or null if {tag} has bit {bit}"),
            Step::NullIfNone { out, value, count } => write!(f, "{out} = {value}, or null if {count} is 0"),
            Step::Whole { out, low, high } => write!(f, "{out} = whole sum of {low} and {high}"),
            Step::Large { out, low, high, is_rest } => write!(f, "{out} = {} number of the large sum of {low} and {high}", if *is_rest { "second" } else { "first" }),
            Step::Average { out, low, high, count, scale } => {
                let sum = high.map_or(vec![*low], |high| vec![*low, high]);
                write!(f, "{out} = {} / {count} / 10^{scale}", list(&sum))
            }
            Step::FloatOrder { out, value, .. } => write!(f, "{out} = order of {value} as float"),
            Step::FromFloatOrder { out, value, .. } => write!(f, "{out} = float with order {value}"),
            Step::KeepPartition { hash } => write!(f, "keep if {hash} is in partition"),
            Step::FindGroup { hash, keys, often_new } => {
                write!(f, "find group {} at {hash}{}", list(keys), if *often_new { ", often new" } else { "" })
            }
            Step::Add { field, value } => write!(f, "group.{field} += {value}"),
            Step::AddFloat { field, value } => write!(f, "group.{field} += {value} as floats"),
            Step::MultiplyFloat { field, value } => write!(f, "group.{field} *= {value} as floats"),
            Step::Sketch { field, hash } => write!(f, "group.{field} counts {hash}"),
            Step::MergeBits { field, value, is_xor } => write!(f, "group.{field} {}= {value}", if *is_xor { "^" } else { "|" }),
            Step::Raise { field, value } => write!(f, "group.{field} = max(group.{field}, {value})"),
            Step::RaiseText { field, value, largest } => {
                write!(f, "group.{field} = {}(group.{field}, {}) as text", if *largest { "max" } else { "min" }, list(value))
            }
            Step::IfBetter { field, words, texts, when } => {
                write!(f, "if {}{} > group.{field}..", when.map_or(String::new(), |when| format!("{when} and ")), list(words))?;
                texts.iter().try_for_each(|(field, BestText { after, text, descending })| {
                    write!(f, ", after {after} words with {} {} group.{field} as text", text[0], if *descending { ">" } else { "<" })
                })
            }
            Step::Set { field, value } => write!(f, "group.{field} = {value}"),
            Step::SetText { field, value } => write!(f, "group.{field} = {} as text", list(value)),
            Step::EndIf => write!(f, "end if"),
            Step::AppendText { field, text, separator, is_item } => write!(f, "append {}{} and {separator:?} to pieces in group.{field}", as_item(*is_item), text[0]),
            Step::OnlyPiece { out, text, separator, is_item } => write!(f, "{out} = piece of {}{} and {separator:?}", as_item(*is_item), text[0]),
            Step::OnlyShort { out, text, is_last, is_item } => write!(f, "{out} = {} of {}{} if it's short", if *is_last { "place" } else { "start" }, as_item(*is_item), text[0]),
            Step::Item { out, value, ty, is_second } => write!(f, "{out} = {} half of {ty:?} item {value}", if *is_second { "second" } else { "first" }),
            Step::MergePieces { field, part, separator } => write!(f, "append pieces {} and {separator:?} to group.{field}", list(part)),
            Step::OnlyGroup => write!(f, "take the only group"),
            Step::GroupAt { numbers } => write!(f, "take the group at {}", list(numbers)),
            Step::CopyText => write!(f, "copy text"),
            Step::Push { hash, fields } => write!(f, "append {} to partition of {hash}", list(fields)),
            Step::Output { cells } => write!(f, "output {}", list(cells)),
            Step::OfText { out, function, text, rest } => write!(f, "{out} = {}{function:?} of {}", if *rest { "rest of " } else { "" }, list(text)),
            Step::Concat { parts } => {
                let part = |part: &TextPart| match part {
                    TextPart::Constant(text) => format!("{text:?}"),
                    TextPart::Text(text) => list(text),
                    TextPart::Number { value, ty, optional } => format!("{value} as {ty}{}", if *optional { " or nothing" } else { "" }),
                    TextPart::InForm { value, form } => format!("{value} as {form:?}"),
                };
                write!(f, "output text of {}", parts.iter().map(part).collect::<Vec<_>>().join(" || "))
            }
            Step::Valid(value) => write!(f, "output null if {value} is 0"),
            Step::CompareTexts { out, op, left, right } => write!(f, "{out} = {} {op:?} {}", list(left), list(right)),
            Step::RowNumber(out) => write!(f, "{out} = number of the row"),
            Step::GroupNumber { out, level } => write!(f, "{out} = number of the group at level {level}"),
            Step::OfGroup { out, level, group, number: 0, .. } => write!(f, "{out} = first row of group {group} at level {level}"),
            Step::OfGroup { out, level, group, number, .. } => write!(f, "{out} = first group at level {} in group {group} at level {level}", level + number),
            Step::FieldOf { out, row, field } => write!(f, "{out} = field {field} of row {row}"),
            Step::Recorded { out, row, field, .. } => write!(f, "{out} = record {row}.{field}"),
            Step::Listed { out, list, number } => write!(f, "{out} = row {number} in list {list}"),
            Step::Found { out, search, end, .. } => write!(f, "{out} = end {end} of search {search}"),
            Step::Merged { out, slid, field, .. } => write!(f, "{out} = frame {slid}.{field}"),
            Step::Larger { out, left, right } => write!(f, "{out} = max({left}, {right})"),
            Step::Smaller { out, left, right } => write!(f, "{out} = min({left}, {right})"),
        }
    }
}
