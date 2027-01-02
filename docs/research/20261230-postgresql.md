# Reading from PostgreSQL

What we measured and read for [our extension for PostgreSQL](../architecture/postgresql.md). How others let people add sources is in the [notes on extensions](20261230-extensions.md).

**How it was measured,** on 2026-12-30: PostgreSQL 18.7 and a small client in Rust on the same Graviton5 with 8 cores, over a socket. The table is `lineitem` of TPC-H at scale factor 1, with 6M rows and 840 MB, all of it in memory. `shared_buffers` had its default of 128 MB. CPU times are from runs next to other jobs, and so are elapsed times unless it says "alone". Each number is the best of three runs. Nothing here says anything about a real network or a slow disk.

## Where the time goes

**Nearly all of it is in PostgreSQL.** For five columns (three whole numbers or dates, two decimals), one connection took 1.23 s alone. In CPU time:

| | Seconds | Share |
|---|---|---|
| PostgreSQL | 1.16 | 83% |
| The kernel, for the socket on its side | 0.06 | 4% |
| The kernel, on our side | 0.11 | 8% |
| Reading the values, with a parser for exactly these columns | 0.07 | 5% |

**Within PostgreSQL,** for a single decimal: going through the rows takes 0.19 s (`count(*)`), finding the column 0.07 more, and turning the values into bytes and messages 0.24. Sending them is the rest of 0.65. (`EXPLAIN (ANALYZE, SERIALIZE BINARY)` tells these apart.)

**ConnectorX found the opposite:** over 85% of the time was in the client. But that was about Pandas, where each value becomes a Python object. ([Wang et al. 2022](https://www.vldb.org/pvldb/vol15/p2994-wang.pdf), section 3.1)

## Which way of asking is the cheapest

CPU seconds of PostgreSQL's process for all 6M rows, without the kernel, and how much it sends:

| | 1 decimal | 5 columns | All 16 |
|---|---|---|---|
| A query with binary results | 0.65 s, 148 MB | 1.17 s, 424 MB | 3.0 s, 1,194 MB |
| `COPY (...) TO STDOUT (FORMAT binary)` | 0.79 s, 148 MB | 1.41 s, 424 MB | 3.3 s, 1,194 MB |
| A query with text results | 0.61 s, 113 MB | 1.33 s, 372 MB | 2.8 s, 1,102 MB |
| `COPY` as text | 0.77 s, 83 MB | 1.61 s, 270 MB | 3.4 s, 802 MB |

- **A normal query beats `COPY`** by 9 to 18%. DuckDB and others use `COPY`, and so did our first idea. A query can also have parameters, and can stop after some rows.
- **Text needs 33 to 44% fewer bytes with `COPY`.** With 1 Gbit/s, that would be faster, because one connection already sends 170 to 370 MB/s here.
- **Whole columns in one value didn't pay off.** `string_agg(int8send(x), NULL)` returns all numbers without anything between them. That took 86 ms instead of 112 for 20,000 pages, and decimals took longer than normal, because they have to be converted first.

## Several connections

Each connection reads ranges of 1,000 pages, as in `WHERE ctid >= '(5000,0)' AND ctid < '(6000,0)'`, and all of them share a snapshot. Measured alone:

| Connections | 5 columns | All 16 |
|---|---|---|
| 1 | 1,231 ms | 3,276 ms |
| 2 | 625 | 1,570 |
| 4 | 348 | 830 |
| 6 | 292 | 674 |
| 8 | 269 | 648 |

PostgreSQL and we share the 8 cores, so more than 4 can't help much here. ConnectorX measured 156 s for one connection, 49 for 4 and 30 for 8, between two machines with 16 virtual cores each and ten times the data. (Table 2 there)

**The finished scan against DuckDB,** alone on the same machine on 2026-12-31. It's the middle of three runs, over 6M rows of `lineitem` and a socket. DuckDB 2.0.1 had as many threads as there are connections, and [handing over whole queries](#whole-queries-within-postgresql) was turned off:

| Connections | 5 columns: ours | DuckDB | All 16: ours | DuckDB |
|---|---|---|---|---|
| 1 | 1,256 ms | 1,487 | 3,288 ms | 3,637 |
| 2 | 640 | 757 | 1,633 | 1,818 |
| 4 | 343 | 411 | 826 | 959 |

- **It isn't quite the same:** DuckDB also calculates a sum or a maximum of each column, which takes 13 ms for five columns and 330 for all 16 with one thread. On the other hand, our times include connecting and asking about the table, about 10 ms, and DuckDB's don't.
- **We need 15 to 17% less time with 5 columns.** With 16, it's 10 to 14% less, but only 1 to 6% if DuckDB's sums are left out. Nearly all of the time is in PostgreSQL, so a faster client can't change much.

**Ranges of `ctid` need PostgreSQL 14,** a normal table and no view. In a partitioned table, the condition goes to each partition.

## How we read the values

CPU seconds of our own process for 6M rows, without the kernel:

| | 1 decimal | 5 columns | All 16 |
|---|---|---|---|
| Going by the type of each value | 0.13 | 0.19 | 0.52 |
| Made for exactly these columns | 0.03 | 0.07 | 0.29 |
| `tokio-postgres` 0.7 with a query, only splitting messages and rows | 0.65 | 0.69 | 0.92 |
| `tokio-postgres` with `COPY`, only splitting messages | 0.39 | 0.45 | 0.59 |

- **Made for the columns is 2 to 4 times as fast.** But it hardly shows in the elapsed time: with 8 connections, 301 ms against 308 with `COPY`, and 269 against 278 with a query.
- **`tokio-postgres` makes an object for each row,** which costs more than reading all of its values.
- **It would add 0.8 MB** to a small program with the runtime and the TLS library that we have, and 50 more crates. Our tool has 41 MB. (Both without debug information)
- **Encryption** costs little: AES-128-GCM runs at 5.6 GB/s for each core here, so 1.2 GB take 0.2 s on each side. (`openssl speed`)
- **The finished client** takes 0.13 s for 6M rows with 5 columns (335 MB) until they're in buffers, over a socket and with the kernel. That's another table than above. Over TCP, it's 0.13 to 0.17, and with TLS 0.24 to 0.26. So nearly all of it is the kernel, and encryption takes 0.1 s.
- **PgBouncer 1.25.1 takes everything that we send early:** the first queries together with the last message of logging in, and for later connections also the password together with the first message. That's with SCRAM, MD5, plain passwords and none, with and without TLS, and in both `session` and `transaction` mode. It also knows how to start TLS without asking. So it needs as few [round trips](#round-trips) as PostgreSQL itself. Other programs of this kind weren't tried.

**With our finished kernel,** in ns for each row, over 6M rows with one connection (2026-12-31, next to other jobs). DuckDB is 2.0.1 with its own extension, where [handing over whole queries](#whole-queries-within-postgresql) was turned off. `events` has numbers, moments, texts and nulls:

| Columns | Server: ours | Server: DuckDB | Client: ours | of that, the kernel | Client: DuckDB |
|---|---|---|---|---|---|
| 2 `bigint`, a date, 2 `numeric(15,2)` | 204 | 253 | 35 | 6 | 108 |
| 3 `bigint`, an integer, a date | 165 | 215 | 29 | 3 | 86 |
| 4 texts | 180 | 222 | 36 | 6.5 | 110 |
| All 16 of `lineitem` | 530 | 640 | 102 | 24 | 266 |
| `bigint`, `timestamptz`, an integer and a `numeric` with nulls, a text | 143 | 187 | 28 | 5 | 85 |

- **The server needs 17 to 24% less with a normal query** than with `COPY`, which DuckDB uses.
- **A single column** takes the kernel 3 ns for each `uuid`, which was with writing its 36 characters (since 2027-01-02, its 16 bytes stay where they are), and 3.5 ns for each `numeric` without a scale or with 25 digits. In simple Rust, these took 38, 27 and 18 ns. Intervals (12 ns) and arrays (43 ns with two numbers) are still done that way.
- **DuckDB also calculated a sum or a maximum of each column,** and we didn't. What that takes over a table of its own is subtracted (2 to 54 ns), and so are the 0.21 s that it takes to start.

<a id="whole-queries-within-postgresql"></a>
## Whole queries of ours

TPC-H at scale factor 1 on the same machine, over a socket, with an index for each key, `l_shipdate` and `o_orderdate`. Alone on 2026-12-31, the middle of three runs, in ms. DuckDB is 2.0.1 with 8 threads. Ours connects for each statement, which is about 8 ms of each time. DuckDB was connected already.

| | Ours | DuckDB, which hands over the query | DuckDB without that |
|---|---|---|---|
| Q1 | 464 | 845 | 434 |
| Q3 | 300 | 239 | 267 |
| Q5 | 244 | 334 | 345 |
| Q6 | 129 | 184 | 89 |
| Q12 | 219 | 211 | 174 |
| Q14 | 118 | 146 | 99 |
| Q18 | 227 | 1,813 | 313 |
| Q3, only `lineitem` there and the others in Parquet | 254 | 214 | 214 |
| Q12, only `orders` there | 83 | 70 | 71 |
| Q14, only `part` there | 33 | 35 | 35 |
| `lineitem` joined with 100 keys from a file | 13 | 221 | 222 |
| With 1,000 keys | 17 | 222 | 219 |
| With 10,000 keys | 49 | 221 | 230 |
| With 100,000 keys | 256 | 227 | 226 |
| One day of `lineitem`, with an index | 12 | 2 | 73 |
| One order, all columns | 9 | 2 | 2 |
| `LIMIT 10` | 9 | 1 | 1 |
| `count(*)` | 107 | 73 | 140 |

- **Keys from a join are where we gain most,** because DuckDB doesn't pass them on. With more than 10,000, only the smallest and largest one counted in this table. [Now it's more](#many-keys).
- **If most of a table is read, the number of connections decides.** DuckDB had 8, and we have at most 4. With the same number, in ms:

  | | Ours: 4 | DuckDB: 4 threads | Ours: 8 | DuckDB: 8 threads |
  |---|---|---|---|---|
  | Q1 | 463 | 515 | 353 | 433 |
  | Q3 | 299 | 312 | 224 | 252 |
  | Q6 | 128 | 117 | 100 | 92 |
  | Q12 | 218 | 214 | 162 | 168 |
  | Q14 | 119 | 123 | 120 | 101 |
  | Q3, only `lineitem` there | 252 | 259 | 187 | 210 |
  | With 100,000 keys | 254 | 269 | 191 | 228 |

- **A whole call with a small query,** with starting the program, takes about 10 ms, and 60 with DuckDB, which first has to load its extension and look at all tables. Each further statement of a call takes about 3 ms for us since the connection is kept, instead of 7 to 8, and 1 to 2 for DuckDB.

**With a server far away,** round trips decide. Whole calls in ms, on 2026-12-31, over a proxy that makes each round trip take 10 or 50 ms, also the one for opening a connection. The table has 1M rows. (`cargo bench -p postgres --bench far`. Before and after three changes, which are described below. Before, other jobs ran as well, but that's a small part of these times)

| | 10 ms: before | now | 50 ms: before | now | 50 ms with SCRAM and TLS: before | now |
|---|---|---|---|---|---|---|
| One row, by its key | 59 | 55 | 220 | 215 | 431 | 426 |
| Some rows, with an index that isn't unique | 72 | 54 | 271 | 215 | 486 | 425 |
| The first 10 rows with a condition | 125 | 56 | 466 | 217 | 856 | 427 |
| Five statements, each with one row | 251 | 164 | 881 | 646 | 1,532 | 857 |
| All of the table, two columns | 215 | 168 | 805 | 688 | 1,081 | 951 |

- **Connections are kept between statements,** so each further one takes two round trips: the catalog together with a new snapshot, and the rows.
- **There's no `EXPLAIN` if the statistics are clear,** because no value of a column with an index is common.
- **If the first rows may be enough, the next range is only asked for once they weren't.** Before, there was always something to cancel at the end, which takes a new connection. And if a table is needed as a whole, all connections start right away.
- **What's left for a single row** is one round trip for TCP, two until the catalog is there, or six with SCRAM, TLS and `sslmode=require`, and one for the rows. Only knowing from an earlier call how a server lets us in saves more, [which we do now](#what-the-next-call-knows).

**What keys cost the server,** for 5,500 of the 110,608 pages of `lineitem` and four columns, on one connection. Without any keys, that's 65 ms:

| Keys, as `l_orderkey = ANY (...)` | 1,000 | 10,000 | 50,000 | 150,000 | 400,000 |
|---|---|---|---|---|---|
| ms | 13 | 16 | 27 | 50 | 113 |

That's only the server. In whole queries, sending them again for each range costs as much on top, so [about 50,000](#many-keys) are worth it. And with an index, in groups and one after the other:

| Keys in each query | 100 | 300 | 1,000 | 3,000 | 10,000 |
|---|---|---|---|---|---|
| 10,000 keys | 85 | 77 | 79 | 82 | 446 |
| 50,000 keys | 282 | 264 | 265 | 255 | 1,637 |

With 10,000 at once, PostgreSQL goes through the whole table.

<a id="many-keys"></a>
**A table of a server wants to know more keys** than the 10,000 that are enough for skipping row groups in files. `lineitem` joined with some of the 1.5M orders from a Parquet file, in ms, alone on 2026-12-31:

| Keys | With an index: before | now | Without one: before | now | DuckDB |
|---|---|---|---|---|---|
| 19,952 | 369 | 62 | 358 | 161 | 320 to 327 |
| 40,033 | 351 | 95 | 355 | 209 | 315 to 319 |
| 100,022 | 350 | 149 | 353 | 347 | 315 to 321 |
| 149,704 | 353 | 184 | 353 | 354 | 314 to 329 |
| 199,905 | 352 | 212 | 356 | 350 | 323 to 330 |
| 1,000,136 | 352 | 350 | 352 | 350 | 334 to 336 |

- **As a condition for each range of pages,** 100,000 keys took 367 ms, and 150,000 even 497, so there's a limit at 50,000, and at half as many as there are pages.
- **PostgreSQL's estimates are misleading here.** It thinks that `l_orderkey` has a quarter of its different values, so it expects 16 rows for each key instead of 4. That's typical for columns where the same values are next to each other, because the sample has them several times. So if its estimate is too large for an index, we count the rows for 1,000 of the keys, which takes a few milliseconds.

**An index isn't better just because few rows come back.** For Q6, `l_shipdate` finds 15% of the rows, of which other conditions leave 2%. That took 290 ms on one connection, and 241 with ranges of pages on four (both next to other jobs). So it counts what the index has to find, which is in the plan as well.

**A query can wait for itself.** If somebody wants to change a table that one of our connections is reading, they wait for us, and everybody who comes later waits for them, also our other connections. PostgreSQL doesn't see a deadlock, because the first connection only waits for its client. `pg_dump` has the same problem with several jobs, and [ends with an error](https://www.postgresql.org/docs/18/app-pgdump.html) then (see `--jobs`). Our other connections give up after a second, and the first one reads the rest.

## Whole queries within PostgreSQL

<a id="groups-over-a-network"></a>
**Over a slow network, groups are up to nine times as fast** as sending all rows, and that's what matters if the server isn't on the same machine. All connections went through a proxy that lets so many bytes through in a second, and makes each round trip take 1 ms. The middle of three runs, in ms, alone on 2027-01-01:

| | Groups come | Rows come | DuckDB, handing over | DuckDB without that |
|---|---|---|---|---|
| **1 Gbit/s:** Q1 without calculations | 379 | 3,400 | 417 | 3,361 |
| Q1 | 498 | 4,000 | 869 | 4,014 |
| By supplier, 10,000 groups | 332 | 1,800 | 338 | 1,788 |
| By month | 269 | 1,400 | 358 | 1,418 |
| **10 Gbit/s:** Q1 without calculations | 379 | 417 | 418 | 462 |
| Q1 | 500 | 472 | 870 | 510 |
| By supplier, 10,000 groups | 297 | 231 | 339 | 289 |
| By month | 264 | 244 | 358 | 286 |

With 10 Gbit/s, sending 185 MB takes 150 ms, but the server prepares the next rows meanwhile. So rows are still faster for some queries then. By supplier, both are about the same with 5 Gbit/s.

<a id="groups-before-a-join-measured"></a>
**In a join, a table is replaced by its groups,** so most of what's true for a single table is true here as well. All tables are on the server. The best of three runs, in ms, alone on 2027-01-01:

| | 1 Gbit/s: groups come | rows come | DuckDB, handing over | DuckDB without that | Same machine: groups come | rows come | DuckDB, handing over | DuckDB without that |
|---|---|---|---|---|---|---|---|---|
| `lineitem` by the nation of the supplier | 389 | 1,800 | 512 | 1,798 | 322 | 243 | 494 | 235 |
| The same with a `LEFT JOIN` from the suppliers | 371 | 2,200 | 1,052 | 2,196 | 311 | 259 | 1,028 | 250 |
| Only one nation, by supplier | 160 | 164 | 141 | 1,794 | 149 | 152 | 121 | 213 |
| `orders` by year and priority, without a join | 196 | 562 | 567 | 568 | 118 | 74 | 71 | 72 |
| TPC-H Q18, where it changes to rows | 1,600 | 1,700 | 1,873 | 2,376 | 253 | 224 | 1,885 | 306 |

- **The keys of a join still go to the server.** For one nation, that leaves 400 of 10,000 suppliers, so nothing is left that groups could save. DuckDB doesn't do that, and needs 1,794 ms unless PostgreSQL does the join.
- **On the same machine, groups are up to 59% slower** than rows, above all with little data.
- **All 22 queries of TPC-H** return the same with and without groups. Only Q1, Q6 and Q18 use them. In most others, the largest table is joined by the number of an order or a part, and that has too many different values.

<a id="first-rows"></a>
**The first rows in some order,** for `ORDER BY ... LIMIT`. The best of three runs, in ms, alone on 2027-01-01. "All" is the same program with `--without "sorting on a server"`:

| | 1 Gbit/s: the first rows | all | DuckDB, handing over | DuckDB without that | Same machine: the first rows | all | DuckDB, handing over | DuckDB without that |
|---|---|---|---|---|---|---|---|---|
| The latest 100 `orders`, with an index | 20 | 1,900 | 52 | 1,870 | 10 | 138 | 32 | 116 |
| The latest 100 of `lineitem` with `l_shipmode = 'AIR'`, with an index | 21 | 1,400 | 171 | 1,408 | 11 | 240 | 151 | 199 |
| 10 `orders` by price, two columns | 85 | 460 | 71 | 466 | 56 | 65 | 51 | 57 |
| 10 of `lineitem` by price, all columns | 227 | 9,800 | 173 | 9,770 | 195 | 842 | 154 | 784 |
| One supplier, 600 rows, with an index | 20 | 18 | 21 | 105 | 11 | 11 | 1 | 66 |

- **PostgreSQL puts all columns together before it sorts,** for each row, unless these are all columns of the table in its own order. For 4,000 pages of `lineitem`, 10 rows with all columns took 44 ms in our order, 17 in its own, and 25 if the query first finds the places with `ctid = ANY (ARRAY(SELECT ctid ...))`. So we do that, and the fourth query takes 195 ms instead of 322.
- **Without an index, DuckDB is a bit faster** if it hands over the query, because PostgreSQL then uses three processes of its own. We have four connections, and need the second step.

**DuckDB 2.0.1 hands over whole queries** if its extension can translate everything in them: joins, groups, conditions and functions. Only the result comes back then, with a single `COPY`. The setting is `pg_enable_remote_pushdown`, and it's on by default. `pg_debug_show_queries` shows what it sends. If anything can't be translated, such as `approx_count_distinct`, it reads all pages in ranges, as before. A small table that's in DuckDB doesn't change that: its keys aren't passed on.

| | Server, CPU time | Elapsed |
|---|---|---|
| `GROUP BY kind` with 5 groups, over 6M rows | 0.65 s instead of 0.90 | 0.5 s instead of 0.6 |
| A table with 200 parts, joined to the 6M rows of `lineitem` with an index, and grouped | 0.03 s instead of 1.17 | 0.15 s instead of 0.75 |

**The same made by each connection for its ranges,** alone on 2026-12-31, in ms. PostgreSQL has three processes for DuckDB's query, which is its default for parallel plans:

| | Ours: 1 connection | 2 | 4 | DuckDB, handing over |
|---|---|---|---|---|
| Sums and a maximum of 5 columns of `lineitem` | 692 | 363 | 195 | 231 |
| `sum(id), sum(amount) GROUP BY kind`, 5 groups | 688 | 356 | 188 | 212 |
| The same by `person`, 90,001 groups | 960 | | 319 | 535 |

Ours don't include putting the groups of all ranges together. For 90,001 groups, these are up to 90,001 rows for each range.

<a id="groups-in-whole-queries"></a>
**In whole queries of ours,** over TPC-H at scale factor 1, on the same machine over a socket. Alone on 2026-12-31, the best of three runs, in ms. "Rows" is the same program with `--without "grouping on a server"`:

| | Groups come | Rows come | DuckDB, handing over | DuckDB without that |
|---|---|---|---|---|
| `count(*)` of `lineitem` | 84 | 106 | 71 | 146 |
| 4 groups with 6 totals, as in Q1 but without calculations | 369 | 408 | 396 | 399 |
| 4 totals of a year | 129 | 146 | 138 | 117 |
| `count(DISTINCT l_shipmode)`, 7 values | 216 | 184 | 1,302 | 200 |
| By day, 2,526 groups | 236 | 227 | 1 | 226 |
| By supplier, 10,000 groups | 287 | 227 | 316 | 231 |
| By part, 200,000 groups | 210 | 226 | 864 | 260 |
| By order, 1.5M groups | 254 | 225 | 1,222 | 238 |
| `orders` by customer, 100,000 groups | 67 | 69 | 274 | 71 |

- **Without a network in between, it hardly makes a difference,** because the server is busy for as long in both cases. But the second query sends 332 MB as rows, and a few KB as groups.
- **By supplier, it takes 26% longer here.** That's 185 MB of rows, and about 6 MB as groups of each range. [Over a network](#groups-over-a-network), it depends on how fast that is.
- **By part and by order, our scan sends rows after all.** At first, we compared the number of groups with the rows of the whole table, and these two took 469 and 353 ms. Now it's about a single range: with `r` rows, and `D` values that are spread over the table, that has about `D · (1 − e^(−r/D))` groups.
- **`GROUP BY l_shipdate` takes DuckDB 1 ms,** because PostgreSQL uses the index on that column for `ORDER BY l_shipdate LIMIT 10`, and stops after 10 days. We make all groups. Handing over the order and the limit together with the groups would do the same for us.

<a id="groups-or-rows"></a>
**Groups or rows, decided while the query runs.** How long a page takes is measured in both ways. ([How](../architecture/postgresql.md#what-else-the-server-does)) Four connections, three runs each, in ms, alone on 2027-01-01. "Rows" is the same program with `--without "grouping on a server"`. The two networks are [simulated](#groups-over-a-network):

| | Same machine | Rows | 5 Gbit/s | Rows | 1 Gbit/s | Rows |
|---|---|---|---|---|---|---|
| `lineitem` by supplier, 10,000 groups | 245, 258, 297 | 219 | 300 to 302 | 377 | 330 to 337 | 1,800 |
| By `l_returnflag`, 3 groups | 227 to 232 | 223 | 261 to 262 | 274 | 259 to 264 | 1,300 |
| 6M events by month, in Warsaw's time | 255, 257, 314 | 195 | 318 to 322 | 341 | 343 to 346 | 1,600 |
| `orders` by year | 74 to 78 | 72 | 94 to 96 | 101 | 99 to 100 | 413 |

- **Over both networks, it always stayed with groups.** They're faster there.
- **On the same machine, it changed to rows in two of three runs** of the first and the third query, which then took 15 to 19% less time. In the other run, it was just above the limit, and as slow as without the whole thing. In another 12 runs with timestamps, by month, day and hour, it changed in 10. While other programs kept the machine busy, it never did.
- **The results were the same** in all 24 runs in which we compared them, before and after changing to rows.
- **Rows from the beginning would still be faster there,** because about a third of the time is over until it's decided.
- **Three things made it decide wrongly at first.** The clock started with the first bytes, and for groups, these only come once a range is over. Only one connection sent rows, so their way to us was the bottleneck, and not the server. And the last ranges with groups looked slow, because they ran next to the first rows. So now the fastest one counts.

<a id="calculations-of-groups"></a>
**Calculations** work with more keys: the server groups by everything that a calculation is about, such as the discount, and we calculate it for each group. On the same machine, without a network, the best of three runs in ms:

| | Groups come | Rows come | DuckDB, handing over | DuckDB without that |
|---|---|---|---|---|
| Q1, with up to 396 groups for each range instead of 4 | 462 | 460 | 845 | 428 |
| Q6, with 3 instead of 1 | 127 | 128 | 185 | 87 |
| By month, with 2,526 days | 235 | 226 | 334 | 227 |
| `WHERE l_shipmode LIKE '%AIL'` | 260 | 244 | 178 | 237 |
| `sum(CASE WHEN l_shipmode IN (...) THEN ... END)` and a `FILTER` | 319 | 304 | 327 | 310 |
| `sum(l_extendedprice * l_quantity)`, by the quantity | 300 | 276 | 303 | 274 |

**DuckDB takes nearly twice as long for Q1 if it hands it over,** because PostgreSQL then multiplies decimals twice for each row, and that's slow. We multiply 396 times for each range.

**It's also less work for the server** if it doesn't calculate anything, and has more groups instead. One process, over `lineitem` with 6M rows, in ms, next to other jobs:

| | It calculates everything | It gets more keys |
|---|---|---|
| Q1 | 2,656 with 4 groups | 1,665 with 396 |
| Q6 | 467 with 1 | 422 with 3 |
| By month | 1,460 with 84 | 910 by day, with 2,526 |

**Timestamps are rounded down there, and that takes longer on the same machine** than sending them, because `date_trunc` with a time zone is slow. 6M events of a year, mixed, in Warsaw's time, the best of three runs in ms:

| | Groups come | Rows come | DuckDB, handing over | DuckDB without that |
|---|---|---|---|---|
| By month, so 8,785 hours for the server | 307 | 188 | 1,019 | 287 |
| By minute, where we choose rows | 187 | 187 | 481 | 347 |

These rows have about 30 bytes each, so nearly 200 MB in all. Over a network with 1 Gbit/s, it's the other way around. Since the day after, we [find out which one it is](#groups-or-rows).

**It changes results.** With another order of texts than that of their bytes, such as `COLLATE "en-US-x-icu"`, `max(w)` over apple, Banana, cherry and Zebra is `Zebra` if it's handed over, and otherwise `cherry`. `w < 'a'` finds nothing or two rows. DuckDB hands over all of this without looking at the collation.

**Grouping costs the server about as much as sending the rows,** if there are few groups. CPU seconds for 6M rows, without parallel plans:

| Query | Groups | Sending the rows | Grouping |
|---|---|---|---|
| `count(*)` and one sum of a `numeric`, by a short text | 5 | 0.57 | 0.61 |
| `count(*)` and three sums, by two texts (TPC-H Q1) | 4 | 1.39 | 1.13 |
| `count(*)` and one sum, by a number | 90,001 | 0.54 | 1.17 |
| The same, by the primary key | 6,000,000 | 0.56 | 3.27 |
| `sum(id)` | 1 | 0.46 | 0.22 |
| `count(*)` | 1 | | 0.17 |

## Conditions, and when an index is better

Five columns. "Pages" means 4 connections that go through all pages, each with the condition:

| Condition | Rows | One query | CPU | Pages | CPU |
|---|---|---|---|---|---|
| `l_shipdate = '1995-06-17'` | 2,534 | 3 ms | 0.00 s | 145 ms | 0.32 s |
| One month | 74,981 | 91 | 0.08 | 148 | 0.37 |
| Three months | 230,066 | 155 | 0.10 | 156 | 0.41 |
| 15 months | 1.1M | 573 | 0.56 | 219 | 0.56 |
| Half of the table | 3.0M | 812 | 0.79 | 353 | 0.90 |
| `l_comment LIKE '%regular%'` | 688,156 | 758 | 0.75 | 281 | 0.82 |
| `l_orderkey BETWEEN 1000000 AND 1100000`, in the order of the table | 99,905 | 24 | 0.02 | 133 | 0.28 |

**DuckDB goes through the pages,** unless PostgreSQL can do [the whole query](#whole-queries-within-postgresql). Its [scanner](https://github.com/duckdb/duckdb-postgres/blob/main/src/postgres_scanner.cpp) adds conditions to the ranges. Somebody measured [10.5 s instead of 0.25](https://github.com/duckdb/duckdb-postgres/issues/369) because of that, for 2 rows out of 10M, and the issue is still open. (Both read by an agent)

**`EXPLAIN` knows it before,** and took 0.05 to 3 ms. For the first condition, it expected 2,362 rows.

## Asking for the keys of a join

Three columns, with 4 connections. Reading the whole table takes 383 to 430 ms and 0.95 s of CPU time.

**The keys are orders,** whose rows are next to each other, and there's an index:

| Keys | Rows | All keys at once, split by connection | 1,000 keys for each query |
|---|---|---|---|
| 500 | 1,630 | 2 ms | |
| 5,000 | 17,325 | 7 | |
| 50,000 | 174,596 | 446 | 91 ms |
| 200,000 | 700,482 | 638 | 146 |
| 400,000 | 1.4M | | 208 |
| 1,000,000 | 3.5M | 879 | |

- **With too many keys in one query, PostgreSQL gives up its index** and goes through the whole table. Here, that happened between 5,000 and 10,000 keys: 200,000 keys took 146 ms in pieces of 5,000, and 1,773 in pieces of 10,000.
- **With 1,000 keys each, even a quarter of all orders is faster** than reading everything.

**The keys are parts,** whose rows are all over the table:

| Keys | Rows | 1,000 keys for each query | Pages, with all keys as a condition | Everything |
|---|---|---|---|---|
| 500 | 14,886 | 14 ms | 211 ms | 383 ms |
| 5,000 | 150,099 | 189, in one piece for each connection | 256 | |
| 10,000 | 300,540 | 415 | | |
| 20,000 | 601,048 | 693 | | |
| 50,000 | 1.5M | 2,047 | 533 | |
| **All 16 columns:** 500 | 14,886 | 26 | 225 | 1,202 |
| 5,000 | 150,099 | 305 | 285 | |
| 20,000 | 601,048 | 941 | 473 | |
| 50,000 | 1.5M | 2,075 | 902 | |

- **What matters is how many rows there are,** and not how many keys. A row by its key takes about 1 µs of CPU time, and 0.16 in a scan with three columns. So up to about 5% of the rows, it's faster with random rows.
- **Without an index, keys still help,** because fewer rows are sent. PostgreSQL makes a hash table of the keys for each query, so with 200,000 keys, that took 4 s of CPU time in ranges of 1,000 pages.
- **On a slow disk,** random rows would be much more expensive.

**Trino does that as well:** its connector [waits up to 20 s](https://trino.io/docs/current/connector/postgresql.html) for the keys of a join, and passes on up to 256 of them. With more, it's only their range, from the smallest to the largest. (Read by an agent)

## What the catalog knows

**One query returns everything** about a table and its columns: types, sizes, indexes and statistics. It took 5 ms.

| | Is it certain? |
|---|---|
| Types, primary keys, unique indexes without a condition | Yes |
| `NOT NULL` | Only if the constraint was checked. In PostgreSQL 18, `NOT NULL ... NOT VALID` also sets `attnotnull`, and then there can be nulls. We tried it. `pg_constraint.convalidated` tells |
| The number of pages, from `pg_relation_size` | Yes, if it's asked after the snapshot. A page of 8 KB has at most 291 rows |
| The number of rows, `reltuples` | No |
| How many different values, `n_distinct` | No. For `l_orderkey`, it says 406,029, and there are 1.5M |
| The smallest and largest value, from `histogram_bounds` | No. For `l_shipdate`, it says 1992-01-03, and the first one is a day earlier |

## What means the same

We compared all pairs of values at the limits of each type with `=`, `<`, `<=` and `<>` in PostgreSQL and ours. There was no difference for whole numbers, decimals, floats with `NaN`, -0 and infinity, booleans, dates, timestamps with and without a zone, times, intervals and text. The database had the language settings `C.UTF-8`. Everywhere else, `<` for text depends on these.

- **Text with `=`** compares bytes, unless the column has a collation that isn't "deterministic", which the catalog says.
- **`name COLLATE "C" < 'x'`** compares bytes as well, whatever the settings are. An index only helps if it was made with `COLLATE "C"`.
- **`char(5)`** ignores spaces at the end: `'ab'::char(5) = 'ab '` is true. As text, it's `ab` without them.
- **`uuid`** ignores how it's written: `'a0ee...'` and `'A0EE...'` are the same.
- **Enums** are in the order in which they were made, and comparing one with something that it doesn't have is an error.
- **`ORDER BY x DESC NULLS LAST`** doesn't use an index, and `ORDER BY x DESC` does. For the 10 last dates, `EXPLAIN` says a cost of 187,577 for the first, and 1.3 for the second. If a column has no nulls, both mean the same.
- **Dates and timestamps can be infinite,** such as `valid_to = 'infinity'`. Ours can be, too, since later that day, and they're stored as the largest number and its negative. PostgreSQL also sends its largest and smallest number for them, so the smallest one has to be changed.
- **`numeric` can be `NaN`,** also with a scale, which ours can't.

**`postgres_fdw`** only passes on built-in functions that always return the same, and [asks for `REPEATABLE READ`](https://www.postgresql.org/docs/18/postgres-fdw.html), so that several scans see the same data. **Trino** passes on `=` and `IN` for text, but not `<`.

## Connections, snapshots and servers

- **Connecting** took 4 ms, and four at once 9. Starting a transaction and exporting its snapshot took 0.4 ms. Over a network with TLS, connecting needs about 6 round trips: one for TCP, two for TLS, and three for the password.
- **A snapshot** can be used by others for as long as the transaction that exported it is open. ([Functions](https://www.postgresql.org/docs/18/functions-admin.html)) That also works on a replica, [since version 10](https://www.postgresql.org/message-id/174791480466.798.17122832105389395178%40wrigleys.postgresql.org). (From a search)
- **On a replica,** a query that's in the way of new data is stopped after a while. [We tried it](#standbys).
- **`COPY` can't be stopped** without closing the connection or asking a second one to cancel it. ([Protocol](https://www.postgresql.org/docs/18/protocol-flow.html))
- **A query that only asks for some rows at a time** never uses several processes. ([Parallel queries](https://www.postgresql.org/docs/18/when-can-parallel-query-be-used.html))
- **A server doesn't notice that a client is gone** until it sends something, unless [`client_connection_check_interval`](https://www.postgresql.org/docs/18/runtime-config-connection.html) is set. It's off by default.

<a id="round-trips"></a>
**How many round trips it takes until the first row is there,** without the one for TCP. The tests count them:

| | Step by step, as `psql` does it | Our first connection | Each later one |
|---|---|---|---|
| **Without TLS:** no password | 2 | 2 | 1 |
| Plain password | 3 | 2 | 1 |
| MD5 | 3 | 2 | 2 |
| SCRAM | 4 | 3 | 2 |
| **With TLS:** no password | 4 | 4 | 2 |
| Plain password | 5 | 4 | 2 |
| MD5 | 5 | 4 | 3 |
| SCRAM, and we don't know who the server is (`sslmode=require`) | 6 | 6 | 3 |
| SCRAM, and its certificate is checked | 6 | 5 | 3 |

- **The first queries go along with the last message of logging in.** But if we can't know yet who the server is, they wait until it has proven that it knows the password. That's the line with `sslmode=require`.
- **From version 17 on, encryption starts without asking for it.** Older servers need one more round trip for each later connection. So does TLS 1.2, for all of them.
- **With `sslmode=prefer`,** the default, a server without TLS takes one more for the first connection.
- **A program in between could forget queries that come so early.** So if nothing comes back for 200 ms, we ask for something small. If the answer to that comes first, they are sent again.

<a id="what-the-next-call-knows"></a>
**What the next call knows** (2027-01-02): it's written down how a server has let us in, so the first connection of the next call doesn't have to find out again. The same round trips as above, until the first row is there. The tests count them:

| | First call | Later calls | Later connections of one call |
|---|---|---|---|
| **Without TLS** (`sslmode=disable`): no password | 2 | 1 | 1 |
| Plain password | 2 | 2 | 1 |
| MD5 | 2 | 2 | 2 |
| SCRAM | 3 | 2 | 2 |
| **With TLS:** no password | 4 | 2 | 2 |
| Plain password, or MD5 | 4 | 3 | 2 or 3 |
| SCRAM, and we don't know who the server is (`sslmode=require`) | 6 | 4 | 3 |
| SCRAM, and its certificate is checked | 5 | 3 | 3 |

- **With `sslmode=prefer` and a server without TLS,** each call takes one more, because we always ask. Otherwise, we'd never notice that it can encrypt by now.
- **Why not three round trips less with `sslmode=require`:** the third one is waiting until the server has proven that it knows the password. Within a call, we don't have to if it has the same certificate as before. Between calls, that would have to be in the file, and whoever changes the file could then get our queries.
- **Why a plain password isn't sent early:** the server could have changed to SCRAM since then, and then it shouldn't get the password itself.

**Measured** as above, over a proxy where each round trip takes 50 ms, alone on the machine. Until the result is there, in ms (`cargo bench -p postgres --bench far`):

| | Without a password or TLS: first call | Later calls | SCRAM and TLS, `sslmode=require`: first call | Later calls | The same, and the certificate is checked: first call | Later calls |
|---|---|---|---|---|---|---|
| One row, by its key | 214 | 162 | 423 | 320 | 371 | 268 |
| The first 10 rows with a condition | 216 | 163 | 425 | 320 | 373 | 269 |
| Five statements, each with one row | 645 | 593 | 854 | 751 | 802 | 698 |
| All of the table, two columns | 698 | 645 | 1,010 | 906 | 958 | 853 |

On the same machine, it makes no difference: 7 to 8 ms for one row, with and without.

<a id="pgbouncer"></a>
**PgBouncer** stands in front of many databases, and lets lots of clients share a few connections. We tried 1.25.1 on 2027-01-01, in front of TPC-H at scale factor 1:

| | What happens |
|---|---|
| `pool_mode = transaction` or `session` | Everything works: several connections in the same snapshot, groups, keys from joins, connections that are kept between statements, and `postgres_query` |
| `pool_mode = statement` | An error, because we need transactions. It says which modes work |
| Prepared statements | Ours have no name, and are only used within the same transaction. So they don't need its support for that |
| Settings | We only send what it knows when a connection starts. All others are `SET LOCAL`, in our transaction. With `?options=-c statement_timeout=5s` in the URL, it refuses us, and says that it doesn't know this setting |
| Cancelling | Arrives at the server, also with Ctrl-C |
| More clients than `max_client_conn` | It refuses a connection, and the others go on |
| A pool with fewer than four connections | It lets all of ours in, and then makes some of them wait for the ones that we have. See below |

**With a small pool, queries waited for themselves** for two minutes, which is its `query_wait_timeout`: with `default_pool_size` 1 or 2, and with `max_db_connections = 3`. Each of the waiting connections had been given a range. Now, if one isn't there in time, another one that has nothing to do reads its range. The same queries take 0.4 to 1.2 s (next to other jobs). That should also help with other programs of this kind, which we haven't tried.

- **If others use the whole pool,** we wait as well, until PgBouncer gives up. The error says that it was the pool. That's also so if the same database is attached twice and the pool only has one connection, because each needs one of its own.

<a id="a-database-from-practice"></a>
## A database as people have it

We made one with everything that databases collect over the years, and read all of it, as the owner and as a user with few rights. That was on 2027-01-01.

**These work:**

- 3,000 tables, one with 1,500 columns, and one that was never analyzed. Attaching takes as long as with a few tables, because we only ask about those in the query.
- 60 partitions and a default one, inherited tables, foreign tables, views (one over 12 joins, one with groups), and materialized views.
- Names with capitals and spaces, such as `pg."Sales Dept"."Big Orders"`, and columns called `select`.
- `jsonb`, `json`, `uuid`, arrays, and domains over other types. As text: enums, `inet`, ranges, `money`, bits, `hstore`, `citext`, `xml`, composite types and `timetz`.
- Columns that are generated, or were dropped.
- `pg_catalog` and `information_schema`.
- Rights for some columns only, and policies for rows. For a table that we may not read, the error says so.
- A standby, also with several connections in the same snapshot.

**These don't:**

- **An array with several dimensions,** unless its column is declared like that, as `integer[][]`. Then it's text, such as `{{1,2},{3,4}}`. PostgreSQL [doesn't check what was declared](https://www.postgresql.org/docs/18/arrays.html), so any array can have more, and our lists only have one type. The error says how to read it as text. DuckDB makes nested lists of what's declared, and has an error for the others, too.
- **A table without any column.** `SELECT *` is an error, and only `count(*)` works.

<a id="standbys"></a>
**A standby can cancel our queries.** If the main server has cleaned up rows that a query may still need, the standby [waits for at most 30 seconds](https://www.postgresql.org/docs/18/hot-standby.html#HOT-STANDBY-CONFLICT) by default before it takes over that change, and then cancels the query. We tried it with a limit of 0 seconds, and a `DELETE` and `VACUUM` on the main server. That closes our connection, with `terminating connection due to conflict with recovery`. Our error says what helps: trying again, `hot_standby_feedback = on`, or a longer `max_standby_streaming_delay`. The next statement works again. With `hot_standby_feedback`, the same query wasn't cancelled.

## Not measured

- A table that's larger than memory, and a real network. A slower one was only [simulated](#groups-over-a-network).
