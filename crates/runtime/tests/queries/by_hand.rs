//! Queries over realistic data that somebody wrote to try things out, with one file for each topic in `by_hand/`. All of them return the same as in DuckDB, apart from
//! the order of the rows. What DuckDB returned is [stored](super::stored), so only new queries need it.
//!
//! To add one, write it into one of the files, or into a new one. Between two queries, there's a line with only a `;`.
//!
//! - The tables are those of TPC-H. `-- Tables: job` at the top of a file is for the films of the Join Order Benchmark, and `-- Tables: hits` for the visits of ClickBench.
//!   `-- Tables: lists` is for Parquet files with lists, see [`tables_with_lists`], `-- Tables: nested` for some with structs, see [`tables_with_structs`], and `-- Tables: events` for a
//!   JSON file, see [`events`]. TPC-H is there as well.
//! - If we differ from DuckDB on purpose, a line before the query says how to write the same for DuckDB: `-- DuckDB: btrim(x, '-') → trim(x, '-')`. If that's not possible,
//!   the query belongs into one of the other tests, with the result that we expect.

use super::{
    common::{LineFormat, all_on_disk, check_any_order, make_engine, open_lines, options, query_in_time, spilled},
    stored::{stored_files, stored_results},
};
use runtime::{Engine, Folder, GroupOptions, JoinOptions, LocalFile, Options, Place, SpillOptions, Zone};
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Splits a query from the lines before it, and returns it for us and for DuckDB.
fn for_both(text: &str) -> [String; 2] {
    let (comments, lines): (Vec<&str>, Vec<&str>) = text.lines().partition(|line| line.starts_with("--"));
    let ours = lines.join("\n").trim().to_string();
    let changes = comments.iter().filter_map(|line| line.strip_prefix("-- DuckDB: "));
    let theirs = changes.fold(ours.clone(), |query, change| {
        let (from, to) = change.split_once(" → ").expect("it says what to replace");
        assert!(query.contains(from), "`{from}` isn't in {query}");
        query.replace(from, to)
    });
    [ours, theirs]
}

/// Files with lists. DuckDB makes them from the tables of TPC-H and the films.
fn tables_with_lists(data: &Path) -> Vec<PathBuf> {
    let table = |name: &str| format!("read_parquet('{}/{name}.parquet')", data.display());
    let (orders, lines, customer, nation) = (table("tpch/tables/orders"), table("tpch/tables/lineitem"), table("tpch/tables/customer"), table("tpch/tables/nation"));
    let (title, movie_keyword, keyword, movie_companies) = (table("job/title"), table("job/movie_keyword"), table("job/keyword"), table("job/movie_companies"));
    let tables = [
        // Short lists, one of them with nulls.
        ("orders_with_lines", 1, format!(
            "SELECT o_orderkey, o_custkey, o_orderdate, parts, prices, modes, returned FROM {orders} JOIN (
                SELECT l_orderkey, list(l_partkey ORDER BY l_linenumber) AS parts, list(l_extendedprice ORDER BY l_linenumber) AS prices, list(l_shipmode ORDER BY l_linenumber) AS modes,
                    list(CASE WHEN l_returnflag = 'R' THEN l_receiptdate END ORDER BY l_linenumber) AS returned
                FROM {lines} WHERE l_orderkey < 600000 GROUP BY l_orderkey
            ) ON l_orderkey = o_orderkey ORDER BY o_orderkey"
        )),
        // Most of these lists are null.
        ("films", 2, format!(
            "SELECT id, title, production_year, keywords, companies, string_split(title, ' ') AS words FROM {title}
            LEFT JOIN (SELECT movie_id, list(k.keyword ORDER BY k.keyword) AS keywords FROM {movie_keyword} AS m JOIN {keyword} AS k ON k.id = m.keyword_id GROUP BY movie_id) AS k ON k.movie_id = id
            LEFT JOIN (SELECT movie_id, list(company_id ORDER BY company_id) AS companies FROM {movie_companies} GROUP BY movie_id) AS c ON c.movie_id = id
            WHERE id % 8 = 0 ORDER BY id"
        )),
        // Lists in lists, and a third of them are empty.
        ("customers", 1, format!(
            "SELECT c_custkey, c_nationkey, coalesce(orders, []) AS orders FROM {customer} LEFT JOIN (
                SELECT o_custkey, list(parts ORDER BY o_orderkey) AS orders
                FROM {orders} JOIN (SELECT l_orderkey, list(l_partkey ORDER BY l_linenumber) AS parts FROM {lines} GROUP BY l_orderkey) ON l_orderkey = o_orderkey WHERE o_custkey < 30000 GROUP BY o_custkey
            ) ON o_custkey = c_custkey WHERE c_custkey < 30000 ORDER BY c_custkey"
        )),
        // Lists that are longer than a batch.
        ("nations", 2, format!(
            "SELECT n_name, keys, comments FROM {nation} JOIN (
                SELECT c_nationkey, list(c_custkey ORDER BY c_custkey) AS keys, list(c_comment ORDER BY c_custkey) AS comments FROM {customer} GROUP BY c_nationkey
            ) ON c_nationkey = n_nationkey ORDER BY n_name"
        )),
    ];
    let file = |folder: &Path, name: &str| folder.join(format!("{name}.parquet"));
    let script = |folder: &Path| tables.iter().map(|(name, version, query)| format!("COPY ({query}) TO '{}' (PARQUET_VERSION V{version});\n", file(folder, name).display())).collect();
    let folder = stored_files("lists", script);
    tables.iter().map(|(name, _, _)| file(&folder, name)).collect()
}

/// Files with structs, and lists of them, as an application would store them. DuckDB makes them from the tables of TPC-H.
fn tables_with_structs(data: &Path) -> Vec<PathBuf> {
    let table = |name: &str| format!("read_parquet('{}/tpch/tables/{name}.parquet')", data.display());
    let (orders, lines, customer, nation, region, part) = (table("orders"), table("lineitem"), table("customer"), table("nation"), table("region"), table("part"));
    // Some orders have no items, and some have none that anybody knows.
    let shop_orders = format!(
        "SELECT o_orderkey AS id, o_orderdate AS day,
            {{'id': c_custkey, 'name': c_name, 'address': {{'street': c_address, 'nation': n_name, 'region': r_name}}, 'balance': CASE WHEN c_acctbal > 0 THEN c_acctbal END}} AS customer,
            CASE WHEN o_orderkey % 32 = 3 THEN [] ELSE items END AS items,
            CASE WHEN o_orderkey % 3 > 0 THEN {{'method': split_part(o_orderpriority, '-', 2), 'clerk': o_clerk}} END AS shipping, o_totalprice AS total
        FROM {orders} JOIN {customer} ON c_custkey = o_custkey JOIN {nation} ON n_nationkey = c_nationkey JOIN {region} ON r_regionkey = n_regionkey LEFT JOIN (
            SELECT l_orderkey, list({{'part': l_partkey, 'supplier': l_suppkey, 'quantity': l_quantity::INTEGER, 'price': l_extendedprice, 'discount': l_discount, 'mode': l_shipmode, 'comment': l_comment,
                'dates': {{'shipped': l_shipdate, 'returned': CASE WHEN l_returnflag = 'R' THEN l_receiptdate END}}, 'tags': CASE WHEN l_linenumber % 4 > 0 THEN [l_shipinstruct, l_linestatus] END}} ORDER BY l_linenumber) AS items
            FROM {lines} WHERE l_orderkey % 32 > 1 GROUP BY l_orderkey
        ) ON l_orderkey = o_orderkey WHERE o_orderkey < 600000 ORDER BY o_orderkey"
    );
    // Structs in lists in structs in lists.
    let shop_customers = format!(
        "SELECT c_custkey AS id, {{'name': c_name, 'phone': c_phone}} AS contact, orders FROM {customer} LEFT JOIN (
            SELECT o_custkey, list({{'id': o_orderkey, 'day': o_orderdate, 'lines': lines}} ORDER BY o_orderkey) AS orders
            FROM {orders} JOIN (SELECT l_orderkey, list({{'part': l_partkey, 'quantity': l_quantity::INTEGER}} ORDER BY l_linenumber) AS lines FROM {lines} GROUP BY l_orderkey) ON l_orderkey = o_orderkey
            WHERE o_custkey < 30000 GROUP BY o_custkey
        ) ON o_custkey = c_custkey WHERE c_custkey < 30000 ORDER BY c_custkey"
    );
    // Maps with a few keys from a text, a number, and to structs. Some parts were never sold, and some have no attributes.
    let shop_products = format!(
        "SELECT p_partkey AS id, p_name AS name, CASE WHEN p_partkey % 50 <> 7 THEN map_from_entries(list_filter([{{'k': 'brand', 'v': p_brand}}, {{'k': 'type', 'v': p_type}}, {{'k': 'size', 'v': p_size::VARCHAR}},
            {{'k': 'container', 'v': CASE WHEN p_partkey % 5 > 0 THEN p_container END}}], lambda e: p_partkey % (len(e.k) + 1) > 0)) END AS attributes, sales, suppliers
        FROM {part} LEFT JOIN (
            SELECT l_partkey, map(list(year ORDER BY year), list(sold ORDER BY year)) AS sales FROM (SELECT l_partkey, year(l_shipdate)::INTEGER AS year, sum(l_quantity)::INTEGER AS sold FROM {lines} GROUP BY ALL) GROUP BY l_partkey
        ) AS s ON s.l_partkey = p_partkey LEFT JOIN (
            SELECT l_partkey, map(list(l_suppkey ORDER BY l_suppkey), list({{'orders': orders, 'last': last}} ORDER BY l_suppkey)) AS suppliers FROM (SELECT l_partkey, l_suppkey, count(*) AS orders, max(l_shipdate) AS last FROM {lines} GROUP BY ALL) GROUP BY l_partkey
        ) AS u ON u.l_partkey = p_partkey WHERE p_partkey < 40000 ORDER BY p_partkey"
    );
    let tables = [("shop_orders", 1, shop_orders), ("shop_customers", 2, shop_customers), ("shop_products", 1, shop_products)];
    let file = |folder: &Path, name: &str| folder.join(format!("{name}.parquet"));
    let script = |folder: &Path| tables.iter().map(|(name, version, query)| format!("COPY ({query}) TO '{}' (PARQUET_VERSION V{version});\n", file(folder, name).display())).collect();
    let folder = stored_files("nested", script);
    tables.iter().map(|(name, _, _)| file(&folder, name)).collect()
}

/// A JSON file with one event for each order, which has the customer, the lines of the order, and some tags. DuckDB makes it.
fn events(data: &Path) -> PathBuf {
    let table = |name: &str| format!("read_parquet('{}/tpch/tables/{name}.parquet')", data.display());
    let script = |folder: &Path| format!(
        "COPY (
            SELECT o_orderkey AS id, o_orderdate::TIMESTAMP + INTERVAL (o_orderkey * 7919 % 86400) SECOND AS moment,
                {{'name': c_name, 'nation': n_name, 'segment': c_mktsegment, 'phones': [c_phone]}} AS customer, items,
                list_filter([lower(split_part(o_orderpriority, '-', 2)), CASE WHEN o_totalprice > 250000 THEN 'large' END, CASE WHEN o_orderkey % 7 = 0 THEN 'say \"hi\"' END], lambda tag: tag IS NOT NULL) AS tags, o_comment AS note
            FROM {} JOIN {} ON c_custkey = o_custkey JOIN {} ON n_nationkey = c_nationkey LEFT JOIN (
                SELECT l_orderkey, list({{'part': l_partkey, 'quantity': l_quantity::INTEGER, 'price': l_extendedprice::DOUBLE, 'mode': l_shipmode, 'returned': CASE WHEN l_returnflag = 'R' THEN l_receiptdate END}} ORDER BY l_linenumber) AS items
                FROM {} WHERE l_orderkey % 32 > 1 GROUP BY l_orderkey
            ) ON l_orderkey = o_orderkey WHERE o_orderkey < 200000 ORDER BY o_orderkey
        ) TO '{}/events.json' (FORMAT json);\n",
        table("orders"), table("customer"), table("nation"), table("lineitem"), folder.display()
    );
    stored_files("events", script).join("events.json")
}

/// Makes these tables ready for us, and returns how to do that in DuckDB, and the files.
fn open(tables: &str, options: Options) -> (Engine, String, Vec<PathBuf>) {
    let data = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().unwrap();
    let all_in = |folder: &str| std::fs::read_dir(data.join(folder)).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "parquet"));
    let mut files: Vec<PathBuf> = match tables {
        "hits" => vec![data.join("hits/hits_0.parquet")],
        "lists" => all_in("tpch/tables").chain(tables_with_lists(&data)).collect(),
        "nested" => all_in("tpch/tables").chain(tables_with_structs(&data)).collect(),
        "events" => all_in("tpch/tables").chain([events(&data)]).collect(),
        "tpch" => all_in("tpch/tables").collect(),
        _ => all_in(tables).collect(),
    };
    files.sort();
    // Far enough from UTC to notice if somebody mixes them up.
    let zone = "Europe/Warsaw";
    let mut engine = make_engine(Options { time_zone: Zone::named(zone).unwrap(), ..options });
    let mut setup = format!("SET TimeZone = '{zone}';\n");
    for file in &files {
        let name = if tables == "hits" { "hits" } else { file.file_stem().unwrap().to_str().unwrap() };
        if name == "events" {
            engine.add(name, open_lines(&engine, LineFormat::Json, vec![Arc::new(LocalFile::open(file).unwrap())]).unwrap());
            let columns = "id: 'BIGINT', moment: 'TIMESTAMP', customer: 'JSON', items: 'JSON', tags: 'JSON', note: 'VARCHAR'";
            setup += &format!("CREATE VIEW {name} AS SELECT * FROM read_json('{}', format = 'newline_delimited', columns = {{{columns}}});\n", file.display());
            continue;
        }
        engine.add(name, engine.open(&[file]).unwrap());
        // The texts of ClickBench aren't marked as such.
        setup += &format!("CREATE VIEW {name} AS SELECT * FROM read_parquet('{}', binary_as_string = true);\n", file.display());
    }
    (engine, setup, files)
}

/// All of these can be explained, and nothing runs for that.
#[test]
fn explained() {
    let mut all = HashMap::new();
    for file in std::fs::read_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/queries/by_hand")).unwrap().map(|file| file.unwrap().path()) {
        let text = std::fs::read_to_string(&file).unwrap();
        let tables = text.lines().find_map(|line| line.strip_prefix("-- Tables: ")).unwrap_or("tpch");
        let (engine, _, _) = &*all.entry(tables.to_string()).or_insert_with(|| open(tables, options()));
        for [query, _] in text.split("\n;\n").map(for_both) {
            let plan = engine.query(&format!("EXPLAIN {query}")).unwrap_or_else(|error| panic!("{query}: {error}"));
            let lines: Vec<String> = plan.rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect();
            assert!(!lines.is_empty() && lines.iter().all(|line| runtime::width_of(line) <= 100 || !line.trim_start().contains(' ')), "{query}: {lines:#?}");
        }
    }
}

#[test]
fn by_hand() {
    compare(options);
}

/// The same with groups and stored tables on disk, as soon as a thread has more than fit into a tiny table. With `ON_DISK=3`, only some of the stored tables, depending on the number.
#[test]
fn by_hand_on_disk() {
    let on_disk = compare(|| {
        let groups = GroupOptions { table_size: 64 << 10, ..GroupOptions::default() };
        // On a real disk, unlike in all other tests.
        let to: Arc<dyn Place> = Arc::new(Folder(std::env::temp_dir()));
        let some = random::number("ON_DISK", 0);
        let joins = JoinOptions { on_disk: Some(some).filter(|some| *some > 0), largest_round: 100_000, ..JoinOptions::default() };
        Options { groups, joins, spill: SpillOptions { to: Some(to), block: 16 << 10..=64 << 10, ..all_on_disk(1 << 20) }, record: true, ..options() }
    });
    println!("{on_disk} of them had groups on disk");
    assert!(on_disk > 100 || std::env::var("BY_HAND").is_ok());
}

/// With `BY_HAND=lists`, only one of the files. Returns how many queries put something on disk, if there's a record of that.
fn compare(options: fn() -> Options) -> usize {
    let mut on_disk = 0;
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let only = std::env::var("BY_HAND").ok();
    let mut files: Vec<PathBuf> = std::fs::read_dir(folder.join("tests/queries/by_hand")).unwrap().map(|file| file.unwrap().path()).collect();
    files.retain(|file| only.as_ref().is_none_or(|only| file.file_stem().unwrap() == &only[..]));
    files.sort();
    assert!(!files.is_empty(), "there's no such file");
    let (mut wrong, mut all) = (vec![], HashMap::new());
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let tables = text.lines().find_map(|line| line.strip_prefix("-- Tables: ")).unwrap_or("tpch");
        let (engine, setup, files) = &*all.entry(tables.to_string()).or_insert_with(|| open(tables, options()));
        let queries: Vec<[String; 2]> = text.split("\n;\n").map(for_both).collect();
        let theirs: Vec<String> = queries.iter().map(|[_, theirs]| theirs.clone()).collect();
        for ([query, _], expected) in queries.iter().zip(stored_results(setup, files, &theirs)) {
            let compare = || match (query_in_time(engine, query, 120), expected) {
                (Ok(ours), Ok(expected)) => {
                    on_disk += !spilled(&ours).is_empty() as usize;
                    check_any_order(query, &ours, &expected)
                }
                (ours, theirs) => panic!("{query}: ours: {:?}, DuckDB: {:?}", ours.err().map(|error| error.to_string()), theirs.err()),
            };
            if let Err(error) = catch_unwind(AssertUnwindSafe(compare)) {
                let error = error.downcast_ref::<String>().cloned().unwrap_or_default();
                wrong.push(format!("{}: {error}", file.file_stem().unwrap().display()));
            }
        }
        println!("{}: {} queries", file.file_stem().unwrap().display(), queries.len());
    }
    assert!(wrong.is_empty(), "{} of them are wrong:\n{}", wrong.len(), wrong.join("\n"));
    on_disk
}
