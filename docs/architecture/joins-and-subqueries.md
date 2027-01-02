# Joins and subqueries

`asmsql --record "<query>"` shows what happens in which order.

## The main idea

- **No join order is planned in advance.** All tables but the last one are stored, so that later ones can look up rows in them. After each, we choose the next one, with what's known by then. A classical optimizer compares whole orders up front, by estimates that are [often far off](https://www.vldb.org/pvldb/vol9/p204-leis.pdf).
- **All lookups come before any copies.** A row is only combined with its matches once it has passed all lookups. That's from [Umbra's authors](https://db.in.tum.de/~birler/papers/diamond.pdf).
- **Subqueries [never run once per row](../clarifications.md#subqueries-and-recursion).** They become constants, or tables of a join.

## How a join runs

```sql
SELECT o_orderdate, sum(l_extendedprice) FROM customer, orders, lineitem
WHERE c_custkey = o_custkey AND o_orderkey = l_orderkey
  AND c_mktsegment = 'BUILDING' AND o_orderdate < DATE '1995-03-15'
GROUP BY o_orderdate
```

```
customer: filter                      → stored: 30,142 keys
orders:   filter, look up o_custkey   → stored: 147,126 rows with o_orderdate
lineitem: look up l_orderkey          → 588,507 rows → groups
```

The numbers are from [TPC-H's tables](../development.md#data-and-tools) at scale factor 1. Reading one table is a **stage**.

1. **Splitting the conditions.** Those about a single table filter it. Equalities between tables become **keys**. All others are checked as soon as a row has a single match in each of their tables, or at the end if there can be several. An outer join also keeps rows for which a condition isn't true, so its conditions about the left side can't filter that. They change the key instead: with `a LEFT JOIN b ON a.k = b.k AND a.x > 5`, it's null if `x` is smaller, and null is never found.
   **A condition after an outer join,** as in `WHERE b.id IS NULL OR b.until < a.day`, is also checked as soon as a row has at most one match in `b`. Without a match, it reads the number of a stored row that's null everywhere. If the condition can fail, it waits until the end. So does one about whether there was a match, or after an `ASOF JOIN`, where the left table can be stored before its matches are known. ([`build/across.rs`](../../crates/compiler/src/build/across.rs))
2. **Choosing the next table.** It's the one with the fewest rows left, after its filter and lookups. So the largest one comes last, and is never stored. Every table is read once in any order, so a wrong choice only means that some rows are stored for nothing. A table can only be stored if a single other one can look up its rows. `orders` has a key for `customer` and one for `lineitem`, so it has to wait until `customer` is done.
   **If the joins form a cycle,** as in `a.store = s.store AND b.store = t.store AND s.id = t.id AND a.week = b.week`, no table has all of its keys in common with a single other one. So one is left out: `s` and `t` are stored by `store`, and their `id` is only compared once a row has both. But if each row of `b` has at most one match in `t`, it also has that one's `id` from then on. If too many rows share a week, `b` is stored by both, and `a` finds its row in `s` before it looks up `b`. That also goes for a table that was stored before, and is read again. ([`joins/progress.rs`](../../crates/compiler/src/optimizer/joins/progress.rs))
3. **Storing it,** with only the columns that something needs later. For `customer`, that's none. If the query returned the customer's name, each order would keep the number of its customer. Rows with the same key are next to each other. They are found by subtracting the smallest key if there are no gaps, with a bitmap if there are few, and otherwise in a hash table.
4. **Looking up.** Generated functions, called **kernels**, find the keys of up to 2,048 rows at once. That says which rows are left, and the number of each match. Stored tables can also filter others with the same key, and row groups without a possible match are skipped.
   **If the key is a column with a dictionary,** each entry is looked up once, and not each row. ([`joins/by_code.rs`](../../crates/runtime/src/joins/by_code.rs)) The thread keeps the number of the match for each entry of the current dictionary, in 4 bytes, and the reader puts that in place of the value, in the same loop that unpacks the codes. A row group usually has another dictionary, and then it starts again.
   - **It starts once as many rows were looked up as there are entries.** If the thread knows how fast both ways are, and dictionaries before had enough rows, it starts right away.
   - **It's measured.** For 4 of 512 batches, the thread goes back to looking up the rows, and then uses what was faster.
   - **It isn't used** for keys with several columns, for numbers that something else needs later, or if null can have a match.
5. **Copying.** The rows of the last table are combined with their matches, as lists of row numbers. Columns are fetched once something asks for them. The rest of the query sees a single table with all columns, and doesn't have to know about joins.

**How many rows are left** comes from file footers, and from samples of about [16,000 rows](../../crates/runtime/src/sample.rs). The filter really runs on these, and the keys that are left are looked up in stored tables. A sample is only taken if a wrong choice could cost more. Storing the 150,000 customers takes [about as long as a sample](../../crates/runtime/src/joins/mod.rs), so that happens right away.

**Joins that aren't inner ones** are **links**. They connect two groups of tables, and each group can be read in any order. Either side can be stored:

- **The right one:** the left one looks up its rows, and keeps those with a match, without one, or all.
- **The left one:** the right one isn't stored, but marks the rows that it finds. Then the stored rows are read again. For outer joins, the right side can also come last, followed by the rows without a match.

**In a chain of outer joins, few rows stay few.** In `few LEFT JOIN a ON a.k = few.k LEFT JOIN b ON b.k = a.j`, `few` filters `a`, and what's left of `a` filters `b`. A row without one of `a` has none of `b` either, so all others are never needed. The same goes if `b` is a subquery with groups: these are only made for what's left of `a`.

**What a condition asks about the right side of an outer join is looked up before it,** as in `a LEFT JOIN b ON a.k = b.k WHERE b.x IN (SELECT y FROM c) OR b.x IS NULL`. That's one more column of `b`. After the join, all of its rows would have to be stored for that. And as null is as good as false in a condition, nobody has to find out which of both `IN` is. ([`joins/marks.rs`](../../crates/compiler/src/optimizer/joins/marks.rs))

**`ASOF JOIN`** is a link where each row only gets its best match, such as the latest price before a trade. The rows of the right side that have the same key are sorted by time while they are stored, and a lookup finds the right one of them. From then on, it's like a key that nothing else has. ([`joins/best.rs`](../../crates/runtime/src/joins/best.rs))

- **Rows are stored in the order of the table,** also within each key. So sorting them often only takes a look at whether they are in order.
- **A search starts from where the last one with the same key ended,** because the left side is often in the order of time as well. If that turns out to be slow, a pyramid over the sorted times is faster: it has the last one of every 8, then of every 8 of these, and so on. All rows of a batch go down one level at a time. ([`joins/search.rs`](../../crates/runtime/src/joins/search.rs))
- **If the match also has to pass other conditions,** the lookup goes on to the next best ones until one does.
- **If the left side is far smaller,** it's stored instead, in the order of time. Each price then belongs to the first trade that isn't earlier, and each thread only keeps the best price for each trade. At the end, a trade without one of its own has the same as the one before it. So 1,000 trades need memory for 1,000 rows, however many prices there are. That's decided from the exact number of rows on the left, and an estimate of the right side. ([`joins/slots.rs`](../../crates/runtime/src/joins/slots.rs))
- **Times that are text** get numbers with the same order, once all rows of a table are stored. Dates have nearly the same bytes at each position, such as 10 digits or only a dash, so the number is calculated from those. For any other texts, it's the place in a sorted list. A row that looks for a match gets a number from the same place, so everything after that is as before. That also goes for periods. ([`text/numbers.rs`](../../crates/compiler/src/text/numbers.rs))

**With two inequalities,** such as `s.started < i.ended AND i.started < s.ended`, the stored rows with the same key are sorted by when they start. Those that pass the first condition are then a range. A pyramid over their ends finds the ones in there that pass the second condition: it has the largest end of every 8 rows, then of every 8 of these, and so on. A search only goes down where something passes. So it takes a few steps for each match, however many rows are in the range, and one very long period doesn't matter for all others. ([`joins/largest.rs`](../../crates/runtime/src/joins/largest.rs))

- **If periods of the same key never overlap,** only the last row of the range can match. That's seen while the table is built, and is common for prices and rates.
- **With more inequalities,** a sample of the stored rows decides which two of them to use. All others are checked for each pair. ([`joins/ends.rs`](../../crates/runtime/src/joins/ends.rs))
- **For `EXISTS` with the smaller side stored,** a row is taken out of the pyramid once it has a match.

**Totals over a range don't need pairs,** such as how many sessions were active in each minute. If the minutes are stored in order, a session is added to the first minute that it counts for, and subtracted from the first one after its end. Once all sessions are read, one pass over the minutes adds everything up. ([`joins/running.rs`](../../crates/compiler/src/optimizer/joins/running.rs))

- **That works for `count`,** and for `sum` and `avg` of whole numbers and decimals. If there's only one inequality, as in running totals, nothing has to be subtracted, so all aggregates are possible.
- **If the numbers are evenly spaced,** as in a calendar, the place of a minute is calculated, and not searched for.
- **If a group is also about the sessions,** as in `GROUP BY s.country, m.minute`, all countries are looked for first, if a sample of the sessions says that they are long enough. Then each group is a row of a table with every minute for each country. ([`combined.rs`](../../crates/compiler/src/optimizer/combined.rs))

<a id="stored-tables-on-disk"></a>
## Stored tables on disk

With `--spill <folder>`, stored tables can take more memory than a query may have. ([`joins/on_disk.rs`](../../crates/runtime/src/joins/on_disk.rs))

1. **While a table is stored,** all stored tables together may take half of the memory limit. If there's more, threads move the rows to partitions by the hash of their key, and the last partitions go to disk. So only as much is written as doesn't fit. A Bloom filter knows all keys, wherever they are.
2. **Whoever looks up rows there** goes on right away with those that have a match in memory. If the key of a row is in a partition on disk and the filter has it, the row waits, also on disk if necessary. Everything else about its table is checked before that. Its texts are copied, also those within JSON, because the part of the file that they are from is gone by then. ([`joins/deferred.rs`](../../crates/runtime/src/joins/deferred.rs))
3. **Then the partitions are loaded,** as many at once as fit, and the rows that waited for them go through the rest of the stage. It's the same generated code, because each part is a normal stored table for as long as it's there.
4. **If the rows that look something up are stored as well,** they carry the columns that are needed of their matches. The table on disk is gone after that, and row numbers never point to it. What rows carry becomes a table again, in which each row has the same number.

**With several tables on disk,** a row waits for a combination of their parts. The parts of all but one table are loaded several times then. At most 256 combinations are possible, and with more, larger parts are loaded. If the key for the second table comes from a match in the first one, that match has to be there before anybody knows the partition. So once the first part is loaded, the row may wait again, for a combination that comes later.

**The plan doesn't change,** because everything it goes by is known about all rows: how many there are, the bounds of their columns, and how many matches a key can have. For the latter, there are only counters by hash, so it can be a bit more than the truth. Grouping by row numbers and before the lookups, and stopping at too many pairs, are off then.

**If rows of the stored table are marked,** as for `EXISTS` with a larger table on the other side, each part is loaded once, also if no row waits for it. Once all rows that waited are done, the part is written again together with its marks. After that, another join can mark it as well, look up its rows, or read it again.

**If its rows come at the end because they had no match,** as in outer joins, each part adds its own ones before the next one is loaded. Rows without a key always stay in memory, because no part has them.

**If a left join has a condition about both sides** apart from the equality, only the last step can look up its right side on disk. A row that's stored can't carry all rows with the same key, because it has to stay once if none of them passes. So before such a table may go to disk, the planner is asked whether there's still a way to finish. ([`Joins::can_be_split`](../../crates/compiler/src/optimizer/joins/mod.rs)) If not, it has to fit into memory.

**What has to fit:** all tables of a query with an `ASOF` join or a recursion, tables that are sorted for an inequality, and those of joins without an equality. The same goes if the order of the last table matters, such as for `string_agg` without `ORDER BY`. The error says which table that is.

## Grouping before the joins

```sql
SELECT s_nationkey, count(*), sum(s_acctbal), avg(c_acctbal) FROM supplier JOIN customer ON c_nationkey = s_nationkey GROUP BY s_nationkey
```

Each of the 10,000 suppliers has about 6,000 customers in its nation, so that's 60 million pairs. They are never made:

```
supplier: group by s_nationkey → 25 rows, with a count and the sum of s_acctbal
customer: look up c_nationkey  → 150,000 rows → groups, where c_acctbal is multiplied with that count
```

- **It's decided right before a query runs,** when the size of each table is known. All [sets of tables](../../crates/compiler/src/optimizer/group_first.rs) that only share one key with the others are compared: how many pairs that saves, and how many rows have to be grouped for it. Smaller tables with a filter are read before that, because often, few of their rows are left. Here, both sides would save about as much, but there are fewer suppliers. After the groups have run, the same is tried again with what's left. So with three tables that share a key, two of them are grouped.
- **The keys are everything that the others need of these tables,** such as other keys of the query, or something that's calculated for a condition about both sides.
- **A count says how many rows a group stands for.** `count` and `sum` are multiplied with that, and an average is a sum divided by a count. Products and sums are taken apart, so `sum(a.x * b.y)` is `sum(sum(a.x) * b.y)`, and `sum(coalesce(a.x, 0) + coalesce(b.y, 0))` is one sum for each. For `min`, `max`, `count(DISTINCT x)` and `DISTINCT`, it makes no difference how often a row comes. Medians, variances and lists need all rows, so with these, nothing is grouped. The same goes for `string_agg(DISTINCT x, ', ')` in a subquery about a single table, because its texts come in the order of that table, which groups don't have.
- **It also works for either side of an outer join.** Then a missing count stands for one row, the one without a match.
- **Nobody knows how many different texts there are,** or numbers from a wide range, or how many pairs pass a condition such as `a.x < b.x`. So the join counts its pairs while it runs. Once there are 32 million, and far more than rows, it stops if what's left will take at least 4 times as long as everything so far. Then the query is planned again, with the number of pairs that it would have made, and of different keys in all tables that are stored by then. If it's unknown how many groups there will be, they are an attempt that ends at half as many as there are rows. For example, each ticket may only belong to one customer. Then something else can be grouped, going by the same counts.
- **If a value fails in the groups or in what's multiplied, or if they need too much memory,** the query runs again without them. It may be about a row without a match, or a sum that gets smaller again.

**That's not the same as grouping before the lookups,** which a thread can do with the rows of the last table, and which is measured while the query runs. It has the same groups at the end, but doesn't need an own query, and can't help if the other tables are what's repeated.

## How many bits sums have

A sum of decimals has 64 bits if the largest value, times the number of rows, is proven to fit. Otherwise, it has 128. That must be known before anything is added up, because a query never runs a second time to find out.

- **Without a join,** the footers of the files say how many rows there are and how large the values can be. For CSV and JSON, it's the size of the files and the digits of the type.
- **With a join,** rows can come many times. The product of all tables is hardly ever small enough, but the last step knows better: all other tables are stored by then, with the most matches that a key has in each of them. So there are two plans for such a query, and this step chooses one. Up to there, both are the same.

In TPC-H and TPC-DS at scale factor 5, three queries have 128 bits. If the result goes to a file, it's only written once the choice is made, because the types of the columns depend on it.

## How subqueries run

In expressions, the first of these that's possible is taken:

1. **A constant,** for a value or `EXISTS` that doesn't depend on the query around it.
2. **A best match,** as in `ASOF JOIN`, if it returns the first row by something that one of its inequalities is about: `(SELECT price FROM p WHERE p.k = t.k AND p.time <= t.time ORDER BY p.time DESC LIMIT 1)`, or `max(p.time)`. The same goes for `LATERAL`.
3. **More tables in the join,** if the subquery only chooses, calculates and filters rows. `EXISTS` becomes a link that says whether there's a match.
4. **A table grouped by its own keys,** if only equalities connect it. `(SELECT max(y) FROM b WHERE b.k = a.k)` becomes a join with `SELECT k, max(y) FROM b GROUP BY k`.
5. **A table for all different values that the outer rows have.** These rows are stored first, and everything in the subquery is grouped by the values. The values are the first table of its `FROM`. If something in brackets has a condition about them before both are joined, that condition stays [open](../../crates/compiler/src/front_end/tables.rs), and whoever joins them checks it. Where that isn't possible, such as on the sides of a `FULL JOIN`, the part that needs the values gets a copy of them.

**If a subquery is what connects two tables,** as in `s JOIN o ON o.id IN (SELECT i.order_id FROM items AS i WHERE i.supplier = s.id)`, its different pairs become a table between them: `SELECT DISTINCT i.supplier, i.order_id FROM items AS i`. Otherwise, all pairs of `s` and `o` would be made first. That's a join like any other, so if few suppliers are left, they filter `items` before its rows are grouped. If the subquery has more conditions about both, the rows that are left still look for a match. It's only done if there are far more pairs than rows in the subquery, going by the sizes of the tables, and not by guesses about filters. ([`joins/between.rs`](../../crates/compiler/src/optimizer/joins/between.rs))

**Most subqueries over the values of a list never become a join.** `(SELECT sum(x) FROM unnest(t.a) AS u(x) WHERE x > 3)` is the same as `list_sum(list_filter(t.a, lambda x: x > 3))`, so that's what the front end makes of it. ([`over_list.rs`](../../crates/compiler/src/front_end/over_list.rs)) The columns of `unnest` stand for the argument of a lambda and its place, and everything else is resolved as usual. Each part of an aggregate has a function of the list. If anything in there isn't possible, such as a second table or a median, the subquery is joined. With about 5 values, most of them take [3 to 29 times less CPU time](../research/20261228-joins-and-subqueries.md#over-a-list-from-the-outer-row).

**All others with an `unnest` go by [numbers](../../crates/compiler/src/front_end/numbers.rs),** and not by the lists and texts from the outer rows. Otherwise, a list would be hashed and copied once for each of its own values. Each different list gets a number, so that equal ones are only calculated once. If `EXISTS` or `IN` just look for something in a list, each row gets one instead, because [finding equal lists would take longer](../research/20261228-joins-and-subqueries.md#over-a-list-from-the-outer-row).

Those in `FROM` also become tables in the join, or one of their own.

**A statement is then several queries** that read each other's results. The planner picks one whose inputs are all there, called a **part**. Its result is stored in memory, and the rest is planned again. If it's a constant, the front end starts over, as if somebody had typed the value.

**Outer tables can filter a subquery.** If one has a condition and shares a key with the subquery, it's read first, but only up to a limit. If few rows are left, their keys filter the subquery's tables before grouping. The same goes for a result that's there already, such as the first of several groupings that are joined.

**If such a filter costs more than it saves, it's left out again.** That's only known once the small result is there: right before the large table is read, its footers and a sample say how many rows would be left. If adding all rows to their groups is faster, the part [stops](../../crates/compiler/src/optimizer/in_vain.rs), and the same query runs without the filter. That's the case for most dashboards: with groupings by month, nearly all rows have a match, and a group costs less than a lookup. Remote tables always keep it, because getting their rows takes far longer, and a server may look for the matches itself.

## What's decided while the query runs, and from what

- **Next table:** stored tables, footers and samples
- **Kind of table:** range and gaps of its keys
- **Order of filters and lookups:** measured time per removed row
- **Looking up entries of a dictionary, or rows:** how many rows and entries there are, then measured time
- **Bloom filter before a hash table:** share of keys found, then measured time
- **Grouping before the lookups:** measured time
- **Leaving out a filter that the planner has added:** footers, a sample, and how much work each group is
- **Grouping some tables before the joins:** exact sizes, and how many pairs there are after the first 32 million
- **Grouping by a stored row instead of its texts:** number of rows left
- **Where to search for the best match:** measured time
- **Reading small tables at once:** their sizes
- **Which partitions of a stored table go to disk, and how many are loaded at once:** how much memory they take

## What's compiled at runtime

Planning only makes pipelines, which are lists of loops. The first thread with a batch generates the code, and all others wait. `asmsql --timing` counts 24 kernels for the example, in about 1 ms.

**Shared by all queries:**

- **Finding keys.** Each kind of table has its own kernels, so they're picked once a stage is finished. For text or several numbers, they are made for the shape of the key: how many numbers, and where texts are. All others get everything as arguments, such as the smallest key.
- **Checking Bloom filters, leaving out rows whose entry has no match, listing the rows of keys, and fetching values** by row number.

**For a single stage:**

- **Making keys** to store or look up, with calculations, and without nulls.
- **Conditions,** also about several tables, with their constants.
- **The rest of the query,** once all other tables are stored. It's specialized for the exact bounds of their values.
- **Grouping before the lookups,** once a thread tries it.

There's another version for batches with nulls.

**Plain Rust** fills all tables and Bloom filters, with hashes from a kernel. It also puts rows with the same key together, marks rows, and searches in ranges.

## What must never break

Mistakes here silently give wrong results:

- **Estimates only decide about speed.** `Facts` keeps them apart from what's certain: the most rows there can be, and the bounds of values. These decide how many bits a sum gets, and which checks are left out.
- **A table may only filter another one if rows without a match are never needed.** In `a LEFT JOIN b`, `b` can't filter `a`. That's also true for skipping row groups.
- **Every condition is checked somewhere,** including keys that were left out. For inner joins, `build/across.rs` decides where.
- **All lists of stages that `Joins::is_valid` accepts give the same rows.**
- **A key is the same number or text in all of its tables.** Null is never found, `NaN` equals `NaN`, and 0 equals -0.
- **"No match" is a number, too.** It comes after those of all keys, and stands for a row where every column is null.
- **The number of a list means the same everywhere,** because it's stored together with the list, and never calculated again.
- **In subqueries,** `count` of nothing is 0, `NOT IN` is never true with a null in the list, and a null among the outer values matches itself.

**Errors need care as well.** A condition in `WHERE` must not fail for a row without a match. So we first assume that nothing fails, and otherwise, the join runs again with these conditions at the end. If a subquery fails that was grouped by its own keys, it runs again, only for the outer values. ([Decisions](../clarifications.md#errors))

## What it can't do well

- **Memory:** stored tables have to fit into the query's limit, or it fails. With `--spill`, [some can go to disk](#stored-tables-on-disk).
- **Without an equality,** all pairs are compared if a condition is about both sides, [but only once](../../crates/compiler/src/optimizer/pairs.rs) if other tables would repeat them, or those that pass one or two inequalities.
- **`ASOF JOIN` with a key and a time from different tables:** if `a.k = b.k` and `c.time >= b.time`, the join of `a` and `c` is stored first.
- **The result of a `FULL JOIN`** is stored before others can be joined with it.

## Where things are

- `crates/compiler/src/front_end/`: `subqueries.rs`, `numbers.rs`, `level.rs`, `tables.rs`
- `crates/compiler/src/optimizer/`: `mod.rs`, `narrow.rs`, `outer_first.rs`, `group_first.rs`
- `crates/compiler/src/optimizer/joins/`: `split.rs`, `rule.rs`, `progress.rs`
- `crates/compiler/src/build/`: `joins.rs`, `links.rs`, `across.rs`
- `crates/compiler/src/finder.rs` and `crates/runtime/src/kernels.rs`: shared kernels
- `crates/runtime/src/program.rs` runs parts, and `crates/runtime/src/joins/` stages
- `crates/runtime/tests/queries/`: `joins.rs`, `as_of.rs`, `periods.rs`, `join_order.rs`, `subqueries.rs`
