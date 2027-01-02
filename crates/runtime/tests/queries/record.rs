//! What a query says about how it ran, and that its decisions are the right ones for data that leaves no doubt.

use crate::{common::*, lines::open_as_they_are};
use compiler::{Optimization, SubqueryFilters, Type};
use runtime::{AddedFilters, Engine, GroupsFirst, MemoryColumn, MemoryTable, Options, lines_of_record};
use std::time::Duration;

/// `few` has 100 rows with the numbers up to 100 as its keys, `more` has 1,000, and `many` has 4 million with those up to 2 million. `x` is never 7.
fn engine(change: impl Fn(&mut Options)) -> Engine {
    let mut options = Options { record: true, ..Options::default() };
    change(&mut options);
    let mut engine = make_engine(options);
    let table = |rows: i64, keys: i64| {
        let column = |value: &dyn Fn(i64) -> i64| MemoryColumn::typed(Type::Int64, &(0..rows).map(value).collect::<Vec<_>>());
        MemoryTable::new(vec![("k".into(), column(&|row| row * 7919 % keys)), ("x".into(), column(&|row| (row * 31 + 5) % 1000 * 2))])
    };
    engine.add("few", table(100, 100));
    engine.add("more", table(1000, 1000));
    engine.add("many", table(4_000_000, 2_000_000));
    // 10 keys with 100 periods each, one after the other. Each key also has one without an end. In `too_long`, some of them end after the next one has started.
    let column = |value: &dyn Fn(i64) -> Option<i64>| MemoryColumn::nullable(Type::Int64, &(0..1000).map(value).collect::<Vec<_>>());
    let end = |row: i64, longer: i64| (row < 990).then_some(row + 10 - row % 3 + longer);
    engine.add("periods", MemoryTable::new(vec![
        ("k".into(), column(&|row| Some(row % 10))),
        ("valid_from".into(), column(&|row| Some(row))),
        ("valid_to".into(), column(&|row| end(row, 0))),
        ("too_long".into(), column(&|row| end(row, row % 2))),
    ]));
    engine
}

/// The parts that ran, with what they are for, and the whole record.
fn parts(engine: &Engine, sql: &str) -> (Vec<String>, String) {
    let result = engine.query(sql).unwrap();
    let part = |entry: &runtime::Entry| if let EntryKind::Part { title, plan } = &entry.kind { Some(format!("{title}: {plan}")) } else { None };
    (result.record.iter().filter_map(part).collect(), record_of(&result))
}

/// Its steps, with how many rows came out of each.
fn steps(engine: &Engine, sql: &str) -> Vec<(String, Option<usize>)> {
    let is_step = |entry: &&runtime::Entry| matches!(entry.kind, EntryKind::Step { .. });
    engine.query(sql).unwrap().record.iter().filter(is_step).map(|entry| (entry.kind.to_string(), entry.rows)).collect()
}

#[test]
fn nothing_is_recorded_without_being_asked() {
    let engine = engine(|options| options.record = false);
    assert!(engine.query("SELECT count(*) FROM few JOIN many ON few.k = many.k").unwrap().record.is_empty());
}

/// Once a part has no rows, nothing that's joined with it is read anymore.
#[test]
fn a_part_without_rows_ends_a_query() {
    let sql = "WITH none AS (SELECT k, count(*) AS n FROM few WHERE x = 7 GROUP BY k)
        SELECT many.k, t.n FROM none JOIN many ON none.k = many.k LEFT JOIN (SELECT k, count(*) AS n FROM many GROUP BY k) AS t ON t.k = many.k";
    let reads_many = |engine: &Engine| parts(engine, sql).0.iter().filter(|part| part.contains("many")).count();
    assert_eq!(reads_many(&engine(|_| {})), 0);
    assert!(reads_many(&engine(|options| _ = options.optimizer.without.insert(Optimization::NothingToDo))) > 0);
    // An outer join still has all rows of the other table.
    let sql = "SELECT few.k, t.n FROM few LEFT JOIN (SELECT k, count(*) AS n FROM many WHERE x = 7 GROUP BY k) AS t ON t.k = few.k";
    let result = engine(|_| {}).query(sql).unwrap();
    assert_eq!(result.rows.len(), 100);
}

/// What a part turns out to be like can make other rules possible.
#[test]
fn learning_about_a_result_changes_the_rest() {
    // Rows of `few` could come several times. But there's just a single one on the other side, so nothing has to be joined.
    let sql = "SELECT few.k FROM few LEFT JOIN (SELECT x % 3 AS y FROM more WHERE k = 5 LIMIT 100) AS t ON t.y = few.k";
    let (parts, others) = parts(&engine(|_| {}), sql);
    assert!(parts.len() == 2 && !parts[1].contains("left"), "{parts:#?}");
    assert!(others.contains("leaving out joins"), "{others}");
}

/// The tables around a subquery run first if they have far fewer rows. If too many of these are left, they are joined together with it instead.
#[test]
fn few_outer_rows_filter_a_subquery() {
    let sql = |condition: &str| format!("SELECT few.k, more.x, t.n FROM few JOIN more ON few.k = more.k LEFT JOIN (SELECT k, count(*) AS n FROM many GROUP BY k) AS t ON t.k = more.k WHERE {condition}");
    let (few, _) = parts(&engine(|_| {}), &sql("few.x < more.x + 5000"));
    assert!(few.iter().any(|part| part.contains("many semi")), "{few:#?}");
    let (never, _) = parts(&engine(|options| options.optimizer.filters = SubqueryFilters::Never), &sql("few.x < more.x + 5000"));
    assert!(never.iter().all(|part| !part.contains("semi")), "{never:#?}");

    // Here, they have 50,000 rows together.
    let sql = "SELECT count(*), sum(t.n), sum(few.x) FROM few JOIN more ON few.k % 2 = more.k % 2 LEFT JOIN (SELECT k, count(*) AS n FROM many GROUP BY k) AS t ON t.k = more.k";
    let (parts, others) = parts(&engine(|_| {}), sql);
    assert!(others.contains("too many rows"), "{others}");
    assert!(parts.iter().all(|part| !part.contains("semi")) && parts.last().is_some_and(|part| part.contains("few") && part.contains("more")), "{parts:#?}");
    let rows = |filters| engine(|options| options.optimizer.filters = filters).query(sql).unwrap().rows.iter().map(|row| format!("{:?}", row.collect::<Vec<_>>())).collect::<Vec<_>>();
    assert_eq!(rows(SubqueryFilters::Adaptive), rows(SubqueryFilters::Never));
}

/// Each `x` comes 4,000 times in `many`, so that's worth grouping. But not if few rows are left of another table, which is found out first.
#[test]
fn tables_are_only_grouped_for_many_rows() {
    let engine = engine(|_| {});
    let is_grouped = |tables: &str| {
        let (parts, others) = parts(&engine, &format!("SELECT a.x, count(*) FROM many AS a JOIN many AS b ON a.x = b.x {tables} GROUP BY a.x"));
        (others.contains("grouping before joins"), parts.len())
    };
    assert_eq!(is_grouped(""), (true, 2));
    assert_eq!(is_grouped("JOIN more ON more.x = a.x WHERE more.k >= 0"), (true, 3));
    // None of these have a match, or only a few.
    assert_eq!(is_grouped("JOIN more ON more.x = a.x WHERE more.k % 7 = 9"), (false, 2));
    assert_eq!(is_grouped("JOIN few ON few.k = a.k"), (false, 1));
    assert_eq!(is_grouped("WHERE a.k IN (SELECT k FROM few)"), (false, 1));

    // Joins promise no order for texts, so tables with these can be grouped as well.
    let (parts, _) = parts(&engine, "SELECT a.k, string_agg(DISTINCT b.x % 7, ',') FROM more AS a JOIN many AS b ON a.k % 10 = b.k % 10 GROUP BY a.k");
    assert!(parts[0].contains("many → distinct 2 columns"), "{parts:?}");
}

/// If groupings are joined, the result of one can filter the others. But that's only worth it if it removes enough, compared with what a group costs.
#[test]
fn filters_that_cost_more_than_they_save_are_left_out() {
    /// Enough for a sample to be worth it.
    const ROWS: usize = 1_000_000;
    let with_texts = |change: &dyn Fn(&mut Options)| {
        let mut engine = engine(change);
        let words = ["north", "east", "south", "west", "a place with a long name", ""];
        let texts: Vec<Option<&str>> = (0..ROWS).map(|row| Some(words[row * 7 % 6])).collect();
        let numbers = MemoryColumn::typed(Type::Int64, &(0..ROWS as i64).collect::<Vec<_>>());
        engine.add("places", MemoryTable::new(vec![("s".into(), MemoryColumn::text(&texts)), ("n".into(), numbers)]));
        engine
    };
    let joined = |key: &str, first: &str, second: &str| format!("SELECT a.k, n, m FROM (SELECT {key} AS k, count(*) AS n FROM {first} GROUP BY 1) AS a LEFT JOIN (SELECT {key} AS k, {second} GROUP BY 1) AS b ON a.k = b.k");
    let (usual, kept) = (with_texts(&|_| {}), with_texts(&|options| options.joins.added_filters = AddedFilters::AlwaysKept));
    let choice = |sql: &str| {
        let (parts, others) = parts(&usual, sql);
        let is_filtered = |parts: &[String]| parts.iter().any(|part| part.contains("semi"));
        let mut rows = [&usual, &kept].map(|engine| engine.query(sql).unwrap().rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect::<Vec<_>>()).collect::<Vec<_>>());
        rows.iter_mut().for_each(|rows| rows.sort());
        assert_eq!(rows[0], rows[1], "{sql}");
        (is_filtered(&parts), others.contains("filter too slow"))
    };
    // 100 of two million keys.
    assert_eq!(choice(&joined("k", "few", "sum(x) AS m FROM many")), (true, false));
    // All rows have one of six texts, and nobody knows that before.
    assert_eq!(choice(&joined("s", "places WHERE n < 100", "sum(n) AS m FROM places")), (true, true));
    // Only a sixth of the rows is left here, but there are so few groups that adding all rows to them is faster. For a long text in each group, it's not.
    let grouped = |second: &str| joined("s", "places WHERE n < 100 AND s = 'west'", second);
    assert_eq!(choice(&grouped("sum(n) AS m FROM places")), (true, true));
    assert_eq!(choice(&grouped("max(s || n) AS m FROM places")), (true, false));
    // A tenth of them is left, but a lookup for each row takes longer than adding all of them to a few groups.
    assert_eq!(choice(&joined("x", "few", "sum(k) AS m FROM many")), (true, true));
    // There can't be many more groups than there are in the first result.
    assert_eq!(choice(&joined("x", "more", "sum(k) AS m FROM many")), (false, false));
}

/// Getting the rows of a remote table takes far longer than looking them up. And some servers look for the matches themselves.
#[test]
fn filters_of_remote_tables_stay() {
    let bytes = ["s,x\n".to_string()].into_iter().chain((0..20_000).map(|row| format!("text {},{row}\n", row % 6))).collect::<String>().into_bytes();
    for is_remote in [false, true] {
        let mut engine = engine(|_| {});
        let table = open_as_they_are(&engine, LineFormat::Csv { delimiter: None }, vec![bytes.clone()], is_remote).unwrap();
        engine.add("texts", table);
        let grouped = |condition: &str| format!("(SELECT s, count(*) AS n FROM texts {condition} GROUP BY s)");
        let (parts, others) = parts(&engine, &format!("SELECT a.s, b.n FROM {} AS a LEFT JOIN {} AS b ON a.s = b.s", grouped("WHERE x < 5"), grouped("")));
        assert!(parts.iter().any(|part| part.contains("semi")), "{parts:?}");
        assert_eq!(others.contains("filter too slow"), !is_remote, "{others}");
    }
}

/// In a chain of outer joins, each table is only needed as far as the one before it has matches there. Otherwise, all four million rows would be stored.
#[test]
fn few_rows_filter_everything_to_their_right() {
    let (parts, others) = parts(&engine(|_| {}), "SELECT few.k, max(a.x), max(b.x) FROM few LEFT JOIN many AS a ON a.k = few.k LEFT JOIN many AS b ON b.k = a.x GROUP BY few.k");
    assert_eq!(parts.len(), 1, "{parts:?}");
    assert!(others.contains("filter by many"), "{others}");
    assert!(!others.contains(" 4,000,000 "), "{others}");
}

/// What a condition says about the right side of an outer join is looked up before it. After it, all of these rows would be stored first.
#[test]
fn matches_are_looked_up_before_outer_joins() {
    let (parts, _) = parts(&engine(|_| {}), "SELECT count(*) FROM few LEFT JOIN many ON many.k = few.k WHERE many.x IN (SELECT x FROM more WHERE k < 5) OR many.x IS NULL");
    assert_eq!(parts.len(), 1, "{parts:?}");
}

/// A condition about a table and about what an outer join adds to it leaves out rows before others are looked up. Here, half of `few` has a match in `more`, and all of these sums are even.
#[test]
fn conditions_over_an_outer_join_come_early() {
    let sql = |least: usize| format!("SELECT count(*), sum(many.x) FROM few LEFT JOIN more ON more.k = few.k + 950 JOIN many ON many.k = few.k
        WHERE (few.x + more.x) % 2 = 1 OR more.k IS NULL AND few.k >= {least}");
    let of_few = |rows: usize| ("scan stored few → probe more (left) → build".to_string(), Some(rows));
    let found = steps(&engine(|_| {}), &sql(100));
    assert!(found.contains(&of_few(0)) && !found.iter().any(|(step, _)| step.contains("scan many → probe")), "{found:?}");
    let found = steps(&engine(|_| {}), &sql(90));
    assert!(found.contains(&of_few(10)), "{found:?}");
    let rows = |sql: &str| engine(|_| {}).query(sql).unwrap().rows.iter().map(|row| format!("{:?}", row.collect::<Vec<_>>())).collect::<Vec<_>>();
    assert_eq!(rows(&sql(90)), rows("SELECT count(*), sum(x) FROM many WHERE k BETWEEN 90 AND 99"));
}

/// A filtered table is tried first, also if the subquery isn't large either.
#[test]
fn few_rows_of_a_table_filter_a_small_subquery() {
    let sql = |share: usize| format!("SELECT count(*), sum(few.x) FROM few WHERE few.x < {share} AND few.x < (SELECT 1000 + sum(more.x) FROM more WHERE more.k = few.k)");
    let (some, _) = parts(&engine(|_| {}), &sql(200));
    assert!(some.iter().any(|part| part.contains("more semi")), "{some:#?}");
    let (all, others) = parts(&engine(|_| {}), &sql(2000));
    assert!(others.contains("too many rows") && all.iter().all(|part| !part.contains("semi")), "{all:#?} {others}");
}

/// If a subquery only calculates what some outer rows need, these don't have to filter it once more.
#[test]
fn subqueries_made_from_outer_rows_are_not_filtered_again() {
    let sql = |rows: usize| format!("SELECT count(*), sum(t.x) FROM more, LATERAL (SELECT many.x FROM many WHERE many.k = more.k AND many.x < more.x ORDER BY many.x DESC LIMIT {rows}) AS t WHERE more.x < 200");
    let (two, others) = parts(&engine(|_| {}), &sql(2));
    assert!(two.iter().any(|part| part.contains("⋈ many")) && two.iter().all(|part| !part.contains("semi")), "{two:#?} {others}");
    // Only a single one is an as-of join.
    let (one, _) = parts(&engine(|_| {}), &sql(1));
    assert!(one.len() == 1 && one[0].contains("(more asof many)"), "{one:#?}");
}

/// But if a condition leaves out some of these rows, they should run first. Here, that's 2,000 of 100,000, and only the outer query says so.
#[test]
fn outer_rows_with_a_condition_filter_what_is_made_from_them() {
    let filters = |condition: &str| {
        let rows = "WITH RECURSIVE r AS (SELECT k, x, 1 AS level FROM more UNION ALL SELECT k + 1000, x, level + 1 FROM r WHERE level < 100)";
        let subqueries = "LEFT JOIN (SELECT k, count(*) AS n FROM more GROUP BY k) AS u ON u.k = r.k LEFT JOIN (SELECT k, string_agg(x, ',') AS s FROM many GROUP BY k) AS t ON t.k = r.k";
        let (parts, _) = parts(&engine(|_| {}), &format!("{rows} SELECT count(*), count(t.s), sum(u.n) FROM r {subqueries} {condition}"));
        let of_many = parts.iter().find(|part| part.contains("many")).expect("it's read once");
        of_many.matches("semi").count()
    };
    assert_eq!([filters(""), filters("WHERE r.level % 50 = 3")], [1, 2]);
}

/// The best matches of a few rows are found by reading the other table, and then only these are stored. If there are many, it's the other way around.
#[test]
fn the_smaller_side_of_an_as_of_join_is_stored() {
    let said = |sql: &str| parts(&engine(|_| {}), sql).1;
    let few = said("SELECT count(*), sum(many.x) FROM few ASOF JOIN many ON many.k = few.k AND many.x <= few.x");
    assert!(few.contains("→ find matches for few") && !few.contains("scan many → build"), "{few}");
    let same = said("SELECT count(*), sum(many.x) FROM more ASOF JOIN more AS many ON many.k = more.k AND many.x <= more.x");
    assert!(!same.contains("find matches for"), "{same}");
}

/// With two inequalities, the matches are found by both of them. If periods of the same key never overlap, each row has at most one match.
#[test]
fn two_inequalities_and_periods() {
    let said = |sql: &str| parts(&engine(|_| {}), sql).1;
    for (end, overlaps) in [("valid_to", false), ("too_long", true)] {
        // Without an end, they go on forever.
        for is_before_end in [format!("many.x < p.{end}"), format!("many.x < coalesce(p.{end}, 1000000)"), format!("(p.{end} IS NULL OR many.x < p.{end})"), format!("(p.{end} > many.x OR p.{end} IS NULL)")] {
            for kind in ["JOIN", "LEFT JOIN"] {
                let sorted = said(&format!("SELECT count(*), sum(p.valid_from) FROM many {kind} periods AS p ON p.k = many.x % 10 AND p.valid_from <= many.x AND {is_before_end}"));
                assert!(sorted.contains(if overlaps { "sorted by range\n" } else { "sorted by range, no overlaps" }), "{kind}, {is_before_end}: {sorted}");
            }
        }
    }
    // An addition that can't be too large, going by the statistics, is no reason to compare all pairs.
    let without_key = said("SELECT count(*) FROM many JOIN more ON many.x < more.x + 10 AND more.k < many.k");
    assert!(without_key.contains("sorted by range"), "{without_key}");
}

/// For totals, nobody has to go through all rows that count for each group. Then the plan says so.
#[test]
fn totals_without_pairs() {
    let said = |sql: &str| parts(&engine(|_| {}), sql).1;
    let of_periods = |aggregates: &str, condition: &str| said(&format!("SELECT m.k, {aggregates} FROM (SELECT DISTINCT k FROM more) AS m JOIN many AS s ON {condition} GROUP BY m.k"));
    for aggregates in ["count(*)", "count(s.x), sum(s.x), avg(s.x)"] {
        let between = of_periods(aggregates, "s.x <= m.k AND m.k < s.k");
        assert!(between.contains("running totals") && between.contains("first to last match"), "{between}");
        let from = of_periods(aggregates, "s.x <= m.k");
        assert!(from.contains("running totals") && from.contains("from first match"), "{from}");
    }
    // Also if a key is from the periods, but only if it has few values.
    let with_key = |key: &str| said(&format!("SELECT m.k, {key}, count(*) FROM (SELECT DISTINCT k FROM more WHERE k < 100) AS m JOIN many AS s ON s.x <= m.k AND m.k < s.k GROUP BY m.k, {key}"));
    assert!(with_key("s.x").contains("running totals"), "{}", with_key("s.x"));
    // That needs far more pairs than groups.
    let short = "SELECT m.k, s.x, count(*) FROM (SELECT DISTINCT k FROM more WHERE k < 100) AS m JOIN many AS s ON s.k <= m.k AND m.k < s.k + 3 GROUP BY m.k, s.x";
    assert!(!said(short).contains("running totals"), "{}", said(short));
    let many_values = with_key("s.k");
    assert!(!many_values.contains("running totals") && many_values.contains("too many rows"), "{many_values}");
    // A filter that can fail only counts for sessions with a minute.
    let looks_for_keys = |filter: &str| {
        let sql = format!("SELECT m.k, s.x, count(*) FROM (SELECT DISTINCT k FROM more WHERE k < 100) AS m JOIN many AS s ON s.x <= m.k AND m.k < s.k WHERE {filter} GROUP BY m.k, s.x");
        parts(&engine(|_| {}), &sql).0.iter().any(|part| part.contains("keys of ranges"))
    };
    assert!(looks_for_keys("s.k > 5") && !looks_for_keys("(s.k || '')::INT > 5"));
    // Nothing can be taken out of a maximum, and floats would be rounded.
    for aggregates in ["max(s.x)", "sum(s.x), min(s.k)", "sum(s.x / 2)", "count(DISTINCT s.x)"] {
        let between = of_periods(aggregates, "s.x <= m.k AND m.k < s.k AND s.k < 20000");
        assert!(!between.contains("running totals"), "{between}");
    }
}

/// The same goes for the values of lists from the outer rows. Looking for a match would hash the whole list for each of its values. A median isn't a function of the list, so that's still a join.
#[test]
fn values_of_outer_lists_are_not_filtered() {
    let sql = "SELECT g.y, (SELECT median(v) FROM unnest(g.l) AS u(v)) FROM (SELECT k % 5 AS y, array_agg(x) AS l FROM few GROUP BY y) AS g";
    let (parts, others) = parts(&engine(|_| {}), sql);
    assert!(parts.iter().any(|part| part.contains("unnest(")) && parts.iter().all(|part| !part.contains("semi")), "{parts:#?} {others}");
}

/// A subquery waits for another one that can filter it, even if that one reads more.
#[test]
fn subqueries_that_filter_others_come_first() {
    let sql = "SELECT t.k, u.n FROM (SELECT k, max(x) AS x FROM many WHERE x < 4 GROUP BY k) AS t LEFT JOIN (SELECT k, count(*) AS n FROM more GROUP BY k) AS u ON u.k = t.k";
    let (parts, _) = parts(&engine(|_| {}), sql);
    assert!(parts[0].contains("many") && parts[1].contains("more"), "{parts:#?}");
}

/// Rows are grouped before a join if that's faster, which only shows while it runs.
#[test]
fn grouping_before_a_join_is_recorded() {
    let sql = "SELECT few.x, sum(many.x) FROM many JOIN few ON few.k = many.k JOIN more ON more.k = many.k GROUP BY few.x";
    let said = |way: GroupsFirst| parts(&engine(|options| options.joins.groups_first = way), sql).1;
    assert!(said(GroupsFirst::Always).contains(" 0 probes"));
    assert!(said(GroupsFirst::Adaptive).contains(" probes, "));
    assert!(!said(GroupsFirst::Never).contains(" pre-aggregated"));
}

/// The record of a query as people see it. Its times are different each time.
fn shown(engine: &Engine, sql: &str, width: usize) -> String {
    let mut record = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")).record;
    // Planning the next part is only there if it takes long.
    record.retain(|entry| entry.kind != EntryKind::Between("plan") || entry.start == Duration::ZERO || !entry.details.is_empty());
    for entry in &mut record {
        (entry.start, entry.time) = (Duration::ZERO, Duration::ZERO);
        for detail in &mut entry.details {
            if let Detail::Probed { time, .. } | Detail::GroupedFirst { time, .. } = detail {
                *time = None;
            }
        }
    }
    lines_of_record(&record, width).into_iter().map(|line| line.text + "\n").collect()
}

fn check_shown(engine: &Engine, sql: &str, width: usize, expected: &str) {
    let found = shown(engine, sql, width);
    assert!(found == expected.trim_start_matches('\n'), "{sql}:\n{found}");
}

/// Steps with their details, and what's between them.
#[test]
fn layout_of_a_join() {
    let sql = "SELECT few.x, count(*) FROM few JOIN more ON few.k = more.k JOIN many ON many.k = more.x WHERE more.x < 1000 GROUP BY few.x ORDER BY 2 DESC, 1";
    check_shown(&engine(|options| options.joins.groups_first = GroupsFirst::Never), sql, 100, "
   step                                               rows     time    start
   plan                                                      0.0 ms   0.0 ms
1  scan few → build                                    100   0.0 ms   0.0 ms
     max 1 row per key
2  scan more → filter → probe few → build               51   0.0 ms   0.0 ms
     max 1 row per key
3  scan many → filter → probe more → group by few.x     51   0.0 ms   0.0 ms
4  sort                                                 51   0.0 ms   0.0 ms
");
    // Names of steps become several lines if they don't fit.
    check_shown(&engine(|options| options.joins.groups_first = GroupsFirst::Never), sql, 60, "
   step                              rows     time    start
   plan                                     0.0 ms   0.0 ms
1  scan few → build                   100   0.0 ms   0.0 ms
     max 1 row per key
2  scan more → filter → probe few      51   0.0 ms   0.0 ms
     → build
     max 1 row per key
3  scan many → filter → probe more     51   0.0 ms   0.0 ms
     → group by few.x
4  sort                                51   0.0 ms   0.0 ms
");
}

/// Steps that run at the same time start after planning as well.
#[test]
fn steps_start_after_planning() {
    let result = engine(|_| {}).query("SELECT count(*) FROM many JOIN few ON few.k = many.k JOIN more ON more.k = many.x").unwrap();
    let (mut plan, mut steps) = (None, vec![]);
    for entry in &result.record {
        match entry.kind {
            EntryKind::Between("plan") => plan = Some(entry.start + entry.time),
            EntryKind::Step { .. } => steps.push(entry.start),
            _ => {}
        }
    }
    assert!(steps.len() == 3 && steps.iter().all(|start| *start >= plan.unwrap()), "{}", record_of(&result));
}

/// Each part has a heading, and steps are numbered through.
#[test]
fn layout_of_several_parts() {
    let sql = "WITH sums AS (SELECT k % 10 AS key, sum(x) AS total FROM more GROUP BY 1)
        SELECT key, total, row_number() OVER (ORDER BY total) AS place FROM sums WHERE total > (SELECT avg(total) FROM sums) ORDER BY place LIMIT 3";
    check_shown(&engine(|_| {}), sql, 100, "
   step                           rows     time    start

   sums                             10   0.0 ms   0.0 ms
   plan                                  0.0 ms   0.0 ms
1  scan more → group by k % 10      10   0.0 ms   0.0 ms

   scalar subquery                   1   0.0 ms   0.0 ms
2  scan sums → aggregate             1   0.0 ms   0.0 ms
     value 99900.0

   subquery 1                        5   0.0 ms   0.0 ms
   plan                                  0.0 ms   0.0 ms
     reuse sums
3  scan sums → filter                5   0.0 ms   0.0 ms
4  window                            5   0.0 ms   0.0 ms

   main query                        3   0.0 ms   0.0 ms
5  scan step 4 → sort → limit 3      3   0.0 ms   0.0 ms
");
}

/// Each table of a `UNION ALL` is a step.
#[test]
fn layout_of_a_union() {
    check_shown(&engine(|_| {}), "SELECT x % 2, count(*) FROM (SELECT x FROM few UNION ALL SELECT x FROM more UNION ALL SELECT k FROM many WHERE k < 5) GROUP BY 1", 100, "
   step                         rows     time    start
   plan                                0.0 ms   0.0 ms
     reading a union in place in subquery 3: (few ∪ more ∪ many)
     merging: (few ∪ more ∪ many) → group by 1 column
1  scan few → group by x % 2           0.0 ms   0.0 ms
2  scan more → group by x % 2          0.0 ms   0.0 ms
3  scan many → group by x % 2      2   0.0 ms   0.0 ms
");
}

/// Rounds that run together are a single step.
#[test]
fn layout_of_a_recursion() {
    check_shown(&engine(|_| {}), "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 100) SELECT max(n) FROM r", 100, "
   step                       rows     time    start

   r (first part)                1   0.0 ms   0.0 ms
   plan                              0.0 ms   0.0 ms
1  scan values                   1   0.0 ms   0.0 ms

   recursion of r              100   0.0 ms   0.0 ms
2  scan last round → filter    100   0.0 ms   0.0 ms

   main query                    1   0.0 ms   0.0 ms
3  scan r → aggregate            1   0.0 ms   0.0 ms
");
}

/// What goes to disk, and what the planner has changed.
#[test]
fn layout_with_rare_details() {
    let spilling = engine(|options| (options.threads, options.spill) = (2, all_on_disk(1 << 20)));
    let record = shown(&spilling, "SELECT k, count(*) FROM many GROUP BY k", 100);
    assert!(record.contains(" partitions, ") && record.contains(" compressed), at "), "{record}");
    let result = engine(|_| {}).query("SELECT few.k FROM few LEFT JOIN more ON more.k = few.k GROUP BY few.k").unwrap();
    assert!(is_changed_by(&result, Optimization::UnneededJoins), "{}", record_of(&result));
}

/// If a statement fails, its session still knows how far it got. Steps without an end have no rows.
#[test]
fn records_of_statements_that_fail() {
    let engine = engine(|_| {});
    let mut session = engine.session();
    assert!(session.query_with("SELECT sum((more.x || 'a')::INTEGER) FROM few JOIN more ON few.k = more.k", &runtime::Cancel::new()).is_err());
    let record = session.take_record();
    let steps: Vec<_> = record.iter().filter(|entry| matches!(entry.kind, EntryKind::Step { .. })).map(|entry| (entry.kind.to_string(), entry.rows)).collect();
    assert_eq!(steps, [("scan few → build".to_string(), Some(100)), ("scan more → probe few → aggregate".into(), None)]);
    assert!(session.take_record().is_empty());
}
