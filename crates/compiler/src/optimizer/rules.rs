//! All rules, in the order in which they run. Each one looks at a single query, and changes it if that makes it better.

use super::Planner;

/// Something that's only there to make statements faster. Without any of these, they return the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Optimization {
    /// Queries that run together, without storing what one of them returns.
    Merging,
    /// Tables with a single row that become constants.
    SingleRows,
    /// Tables of a `UNION ALL` that are read right where they are needed.
    ReadingInPlace,
    /// Columns and aggregates that nobody needs.
    UnusedColumns,
    /// Tables of a `UNION ALL` without any row that's needed, which aren't read.
    UnneededSides,
    /// Nothing is read if there won't be any rows, because something else has none.
    NothingToDo,
    /// Joins that only look for the first match, because it makes no difference how often a row comes.
    FirstMatches,
    /// A table with different pairs, if a subquery is all that connects two others.
    TablesBetween,
    /// Tables that are grouped before they are joined, if their rows would come many times otherwise.
    GroupingFirst,
    /// Tables that make groups of their own rows, such as those on a server.
    GroupingThere,
    /// The same for the first rows in some order.
    SortingThere,
    /// Outer joins that add nothing that's needed, or only the key of another one, and `DISTINCT` over rows that are different already.
    UnneededJoins,
    /// Conditions that are checked as early as possible.
    EarlyConditions,
    /// Small tables that filter larger ones, before these are grouped or compared.
    Narrowing,
    /// All rounds of a recursion that run one after the other, without planning each of them.
    RoundsAtOnce,
    /// The best row of each partition, which groups can find without sorting.
    BestRows,
    /// Subqueries over the values of a list that become functions of it, in place of a join.
    ListFunctions,
    /// Columns that are only read for the rows that a `LIMIT` leaves.
    ReadingLate,
}

impl Optimization {
    pub const ALL: [Optimization; 18] = [
        Optimization::Merging,
        Optimization::SingleRows,
        Optimization::ReadingInPlace,
        Optimization::UnusedColumns,
        Optimization::UnneededSides,
        Optimization::NothingToDo,
        Optimization::FirstMatches,
        Optimization::TablesBetween,
        Optimization::GroupingFirst,
        Optimization::GroupingThere,
        Optimization::SortingThere,
        Optimization::UnneededJoins,
        Optimization::EarlyConditions,
        Optimization::Narrowing,
        Optimization::RoundsAtOnce,
        Optimization::BestRows,
        Optimization::ListFunctions,
        Optimization::ReadingLate,
    ];
}

/// For the record of a statement.
impl std::fmt::Display for Optimization {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Optimization::Merging => "merging",
            Optimization::SingleRows => "using a single row as constants",
            Optimization::ReadingInPlace => "reading a union in place",
            Optimization::UnusedColumns => "removing unused columns",
            Optimization::UnneededSides => "leaving out sides",
            Optimization::NothingToDo => "a table without rows",
            Optimization::FirstMatches => "only looking for first matches",
            Optimization::TablesBetween => "a table between others",
            Optimization::GroupingFirst => "grouping before joins",
            Optimization::GroupingThere => "grouping on a server",
            Optimization::SortingThere => "sorting on a server",
            Optimization::UnneededJoins => "leaving out joins",
            Optimization::EarlyConditions => "moving conditions",
            Optimization::Narrowing => "filtering by a small table",
            Optimization::RoundsAtOnce => "running all rounds at once",
            Optimization::BestRows => "grouping for the best rows",
            Optimization::ListFunctions => "functions of lists",
            Optimization::ReadingLate => "reading columns late",
        })
    }
}

pub struct Rule {
    /// `None` if nothing would run without it.
    pub of: Option<Optimization>,
    /// Gets the number of a query. Returns whether it changed something.
    pub apply: fn(&mut Planner, usize) -> bool,
}

/// Those that go by what a query reads. So everything that it reads comes first.
pub const UP: &[Rule] = &[
    Rule { of: Some(Optimization::SingleRows), apply: |planner, query| planner.use_single_rows(query) },
    Rule { of: Some(Optimization::Merging), apply: |planner, query| planner.merge(query) },
    Rule { of: Some(Optimization::Merging), apply: |planner, query| planner.join_directly(query) },
    Rule { of: Some(Optimization::ReadingInPlace), apply: |planner, query| planner.read_in_place(query) },
    Rule { of: Some(Optimization::UnneededJoins), apply: |planner, query| planner.drop_distinct(query) },
    Rule { of: Some(Optimization::EarlyConditions), apply: |planner, query| planner.move_own_conditions(query) },
    Rule { of: Some(Optimization::UnneededSides), apply: |planner, query| planner.drop_sides(query) },
    Rule { of: Some(Optimization::NothingToDo), apply: |planner, query| planner.drop_tables(query) },
    Rule { of: Some(Optimization::NothingToDo), apply: |planner, query| planner.drop_empty_sides(query) },
    Rule { of: Some(Optimization::Narrowing), apply: |planner, query| planner.narrow_side(query) },
];

/// Those that go by what's needed of its result. So everything that reads it comes first.
pub const DOWN: &[Rule] = &[
    Rule { of: Some(Optimization::UnusedColumns), apply: |planner, query| planner.remove_columns(query) },
    Rule { of: Some(Optimization::EarlyConditions), apply: |planner, query| planner.move_conditions(query) },
    Rule { of: Some(Optimization::BestRows), apply: |planner, query| planner.find_best_rows(query) },
    Rule { of: None, apply: |planner, query| planner.prepare_joins(query) },
    Rule { of: Some(Optimization::UnneededJoins), apply: |planner, query| planner.drop_joins(query) },
    Rule { of: Some(Optimization::FirstMatches), apply: |planner, query| planner.find_first_matches(query) },
    Rule { of: Some(Optimization::TablesBetween), apply: |planner, query| planner.join_between(query) },
    Rule { of: Some(Optimization::UnneededJoins), apply: |planner, query| planner.look_through_keys(query) },
    Rule { of: Some(Optimization::EarlyConditions), apply: |planner, query| planner.mark_early(query) },
    Rule { of: Some(Optimization::EarlyConditions), apply: |planner, query| planner.filter_before_pairs(query) },
    // Conditions can make a simpler join of another one.
    Rule { of: None, apply: |planner, query| planner.separate_joins(query) },
    Rule { of: Some(Optimization::EarlyConditions), apply: |planner, query| planner.compare_pairs_first(query) },
    Rule { of: Some(Optimization::Merging), apply: |planner, query| planner.join_each_time(query) },
    Rule { of: Some(Optimization::Narrowing), apply: |planner, query| planner.narrow_by_results(query) },
    Rule { of: Some(Optimization::Narrowing), apply: |planner, query| planner.try_outer_first(query) },
];
