//! Compares the order in which the tables of a join are read with other orders, to see how far it is from the best one.
//!
//! ```sh
//! cargo bench -p cli --bench orders                  # all queries: TPC-H, TPC-DS, the Join Order Benchmark, and synthetic ones
//! cargo bench -p cli --bench orders -- tpch job/1    # only those with one of these in their name
//! ORDERS=50 cargo bench -p cli --bench orders        # tries 50 random orders for each query, instead of 12
//! ORDERS=0 cargo bench -p cli --bench orders         # tries no others, which takes far less time
//! ```
//!
//! It tries every table as the last one, and some random orders. Those that take much longer than the usual one are stopped. If a query
//! has several joins, such as in subqueries, each of them counts on its own.
//!
//! Our memory allocator keeps what's freed, so each of the benchmarks should have a process of its own.
//!
//! All of this takes a while. If others measure something on the same machine, set `LOCK` to the path of the file that everyone locks
//! with `flock`. Then it's only held for one query at a time, with all of its orders.

#[path = "../../runtime/tests/queries/orders.rs"]
mod orders;

use orders::{random_rule, with_last};
use runtime::{Cancel, Engine, Error, JoinOptions, JoinRule, JoinedRows, Options, Stage, use_large_regions};
use std::{
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        mpsc::{RecvTimeoutError, channel},
    },
    time::{Duration, Instant},
};

struct Query {
    name: String,
    /// With paths of files as the names of tables.
    sql: String,
}

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().expect("see scripts/data.sh")
}

/// Replaces each `{table}` by its file.
fn over_files(sql: &str, folder: &Path) -> String {
    let mut parts = sql.split('{');
    let start = parts.next().unwrap().to_string();
    parts.fold(start, |sql, part| {
        let (table, rest) = part.split_once('}').expect("every name ends");
        format!("{sql}'{}'{rest}", folder.join(format!("{table}.parquet")).display())
    })
}

fn tpch() -> Vec<Query> {
    let sql = |number: usize| fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("benches/tpch/q{number:02}.sql"))).unwrap();
    [3, 5, 7, 8, 9, 10, 12, 14, 19].map(|number| Query { name: format!("tpch/{number}"), sql: over_files(&sql(number), &data().join("tpch/tables")) }).into()
}

/// The Join Order Benchmark.
fn job() -> Vec<Query> {
    let folder = data().join("job");
    let mut names: Vec<String> = fs::read_dir(folder.join("queries")).unwrap().filter_map(|file| {
        let name = file.unwrap().file_name().into_string().unwrap();
        name.strip_suffix(".sql").filter(|name| name.starts_with(|c: char| c.is_ascii_digit())).map(String::from)
    }).collect();
    names.sort_by_key(|name| (name[..name.len() - 1].parse::<usize>().unwrap(), name.clone()));
    let query = |name: String| {
        let sql = fs::read_to_string(folder.join(format!("queries/{name}.sql"))).unwrap();
        // This name is reserved in DuckDB.
        let sql = sql.replace("AS at,", "AS akat,").replace("AS at\n", "AS akat\n").replace(" at.", " akat.").replace("(at.", "(akat.");
        // Each table comes as `name AS alias`.
        let mut words: Vec<String> = sql.trim().trim_end_matches(';').split(' ').map(String::from).collect();
        for i in 1..words.len() {
            let table = words[i - 1].rsplit('\n').next().unwrap();
            let file = folder.join(format!("{table}.parquet"));
            if words[i] == "AS" && !table.is_empty() && file.exists() {
                let before = words[i - 1].len() - table.len();
                words[i - 1] = format!("{}'{}'", &words[i - 1][..before], file.display());
            }
        }
        Query { name: format!("job/{name}"), sql: words.join(" ") }
    };
    names.into_iter().map(query).collect()
}

/// All queries of TPC-DS. The order was never tuned on them. Their tables are in the engine by their names.
fn tpcds() -> Vec<Query> {
    let all = include_str!("../../runtime/tests/queries/tpcds.sql").split("-- query ").skip(1);
    all.map(|part| part.split_once('\n').unwrap()).map(|(number, sql)| Query { name: format!("tpcds/{number}"), sql: sql.into() }).collect()
}

fn add_tpcds(engine: &mut Engine) {
    for file in fs::read_dir(data().join("tpcds/export")).unwrap().map(|file| file.unwrap().path()) {
        if let Some(name) = file.file_name().unwrap().to_str().unwrap().strip_suffix(".parquet") {
            engine.add(name, engine.open(&[&file]).unwrap());
        }
    }
}

/// Tables where good estimates are hard: some keys are far more common than others, columns depend on each other, and similar values
/// are close together.
const TABLES: [(&str, &str); 10] = [
    ("facts", "SELECT i::INTEGER id, (hash(i) % 100000)::INTEGER a, (1000000 * pow((hash(i, 1) % 1000000) / 1e6, 4))::INTEGER b, (hash(i, 2) % 1000)::INTEGER c, \
        (i // 2740)::INTEGER \"day\", (hash(i, 3) % 1000)::INTEGER v FROM range(10000000) t(i)"),
    ("others", "SELECT i::INTEGER id, (hash(i, 4) % 100000)::INTEGER a, (1000000 * pow((hash(i, 5) % 1000000) / 1e6, 4))::INTEGER b, (hash(i, 6) % 3650)::INTEGER \"day\", \
        (hash(i, 7) % 1000)::INTEGER w FROM range(3000000) t(i)"),
    // The region follows from the kind.
    ("a", "SELECT i::INTEGER id, (hash(i, 8) % 100)::INTEGER kind, (hash(i, 8) % 100 // 10)::INTEGER region, (hash(i, 9) % 50)::INTEGER size FROM range(100000) t(i)"),
    // The price goes up, and small numbers are the common ones in the facts.
    ("b", "SELECT i::INTEGER id, (i // 100 + hash(i, 10) % 50)::INTEGER price, (hash(i, 11) % 1000)::INTEGER c, 'item ' || hash(i, 12) % 5000 AS name FROM range(1000000) t(i)"),
    ("c", "SELECT i::INTEGER id, (i % 20)::INTEGER \"group\", 'name ' || i AS name FROM range(1000) t(i)"),
    ("days", "SELECT i::INTEGER \"day\", (i // 365)::INTEGER \"year\", (i % 7)::INTEGER weekday FROM range(3650) t(i)"),
    // Text that is short, one of a few, of the usual length, or long. Only the second one compresses well.
    ("docs", "SELECT i::INTEGER id, (hash(i, 13) % 1000)::INTEGER kind, substring(md5(i::VARCHAR), 1, 10) AS short, 'category number ' || hash(i, 14) % 50 AS few, \
        md5(i::VARCHAR) || ' ' || substring(md5((i + 7)::VARCHAR), 1, 10) AS usual, repeat(md5(i::VARCHAR) || md5((i * 3)::VARCHAR) || ' ', 4) AS long FROM range(1000000) t(i)"),
    // The user of an event is always the one of its session, as in many real tables that have a key more often than necessary.
    ("users", "SELECT i::INTEGER id, (hash(i, 15) % 1000)::INTEGER kind, (hash(i, 16) % 1000)::INTEGER w FROM range(1000000) t(i)"),
    ("sessions", "SELECT i::INTEGER id, (hash(i, 17) % 1000000)::INTEGER \"user\", (hash(i, 18) % 1000)::INTEGER kind FROM range(3000000) t(i)"),
    ("events", "SELECT (hash(i, 19) % 3000000)::INTEGER session, (hash(hash(i, 19) % 3000000, 17) % 1000000)::INTEGER \"user\", (hash(i, 20) % 1000)::INTEGER v FROM range(10000000) t(i)"),
];

const SYNTHETIC: [(&str, &str); 24] = [
    ("small tables", "SELECT count(*) FROM {c} c, {days} d WHERE c.id = d.\"day\""),
    ("four small tables", "SELECT count(*) FROM {a} a, {c} c, {days} d, {c} c2 WHERE a.size = c.id AND c.\"group\" = d.\"day\" AND a.kind = c2.id AND a.id < 5000 AND c2.\"group\" < 5"),
    ("no filter", "SELECT sum(v), sum(price) FROM {facts} f, {b} b, {c} c WHERE f.b = b.id AND f.c = c.id"),
    ("common keys", "SELECT sum(v), sum(w) FROM {facts} f, {b} b, {a} a, {others} o WHERE f.b = b.id AND f.a = a.id AND o.id = f.id AND b.price < 20 AND a.kind < 50"),
    ("rare keys", "SELECT sum(v), sum(w) FROM {facts} f, {b} b, {a} a, {others} o WHERE f.b = b.id AND f.a = a.id AND o.id = f.id AND b.price > 9900 AND a.kind < 50"),
    ("related conditions", "SELECT sum(v), sum(w) FROM {facts} f, {others} o, {a} a WHERE f.a = a.id AND o.id = f.id AND a.kind = 17 AND a.region = 1 AND a.kind < 20"),
    ("impossible conditions", "SELECT sum(v), sum(w) FROM {facts} f, {others} o, {a} a WHERE f.a = a.id AND o.id = f.id AND a.kind = 17 AND a.region = 5"),
    ("sorted by day", "SELECT sum(v), sum(w) FROM {facts} f, {others} o, {days} d WHERE f.\"day\" = d.\"day\" AND o.id = f.id AND d.\"year\" = 3"),
    ("sorted by day, other table", "SELECT sum(v), sum(w) FROM {facts} f, {others} o, {days} d WHERE o.\"day\" = d.\"day\" AND o.id = f.id AND d.\"year\" = 3"),
    ("values close together", "SELECT sum(v), sum(price) FROM {facts} f, {b} b, {a} a WHERE f.b = b.id AND f.a = a.id AND b.price BETWEEN 5000 AND 5100 AND a.kind < 30"),
    ("conditions on both", "SELECT sum(v), sum(price) FROM {facts} f, {b} b WHERE f.b = b.id AND f.v < 3 AND b.price > 5"),
    ("conditions on both, turned around", "SELECT sum(v), sum(price) FROM {facts} f, {b} b WHERE f.b = b.id AND f.v < 900 AND b.name = 'item 77'"),
    ("cycle", "SELECT c.\"group\", count(*) FROM {facts} f, {b} b, {c} c WHERE f.b = b.id AND f.c = c.id AND b.c = c.id AND c.\"group\" < 5 GROUP BY c.\"group\""),
    ("cycle, few", "SELECT count(*) FROM {facts} f, {others} o, {b} b, {c} c WHERE f.b = b.id AND o.id = f.id AND f.c = c.id AND b.c = c.id AND c.name = 'name 5'"),
    ("cycle of facts", "SELECT count(*) FROM {facts} f, {others} o, {a} a WHERE f.a = a.id AND o.a = a.id AND f.\"day\" = o.\"day\" AND a.kind = 5"),
    ("star", "SELECT sum(v) FROM {facts} f, {a} a, {b} b, {c} c, {days} d WHERE f.a = a.id AND f.b = b.id AND f.c = c.id AND f.\"day\" = d.\"day\" \
        AND a.region = 3 AND b.price < 3000 AND c.\"group\" = 7 AND d.weekday = 2"),
    ("star, one is rare", "SELECT sum(v) FROM {facts} f, {a} a, {b} b, {c} c, {days} d WHERE f.a = a.id AND f.b = b.id AND f.c = c.id AND f.\"day\" = d.\"day\" \
        AND a.kind = 3 AND a.size = 7 AND b.price < 9000 AND c.\"group\" < 17 AND d.weekday < 6"),
    ("several matches", "SELECT count(*), sum(v), sum(w) FROM {facts} f, {others} o, {a} a WHERE f.a = a.id AND o.a = a.id AND a.kind = 9 AND o.w < 100"),
    ("two large tables", "SELECT count(*), sum(v), sum(w) FROM {facts} f, {others} o WHERE f.id = o.id AND f.v < 500 AND o.w < 700"),
    ("two large tables, one side is rare", "SELECT count(*), sum(v), sum(w) FROM {facts} f, {others} o WHERE f.id = o.id AND f.v = 500"),
    ("an or over two tables", "SELECT count(*), sum(v) FROM {facts} f, {b} b, {a} a WHERE f.b = b.id AND f.a = a.id AND (b.price < 30 AND a.kind = 4 OR b.price > 9000 AND a.kind = 5)"),
    ("compares two tables", "SELECT count(*), sum(w) FROM {facts} f, {others} o, {a} a WHERE f.id = o.id AND f.a = a.id AND f.\"day\" < o.\"day\" AND f.v < o.w AND a.kind < 20"),
    ("text condition on a large table", "SELECT count(*), sum(v) FROM {facts} f, {b} b, {c} c WHERE f.b = b.id AND f.c = c.id AND b.name LIKE '%77%' AND c.\"group\" = 1"),
    ("filter through a chain", "SELECT count(*), sum(v), sum(w) FROM {facts} f, {others} o, {b} b, {c} c WHERE f.id = o.id AND o.b = b.id AND b.c = c.id AND c.name = 'name 9'"),
];

/// Joins that only differ in how many rows are left, and in what the result needs of them.
fn varied() -> Vec<(String, String)> {
    let mut queries = vec![];
    let mut add = |name: String, sql: String| queries.push((name, sql));
    // Reading text for only a few rows can be more work than storing more rows of another table.
    for text in ["short", "few", "usual", "long"] {
        for (docs, others) in [(1, 10), (1, 300), (50, 10), (50, 300), (500, 300)] {
            let conditions = format!("o.b = d.id AND d.kind < {docs} AND o.w < {others}");
            add(format!("{text} text, {docs} and {others} of 1000 left"), format!("SELECT count(*), max(d.{text}) FROM {{docs}} d, {{others}} o WHERE {conditions}"));
        }
        let conditions = "o.b = d.id AND o.a = a.id AND d.kind < 20 AND a.kind < 5";
        add(format!("{text} text, three tables"), format!("SELECT count(*), max(d.{text}) FROM {{docs}} d, {{others}} o, {{a}} a WHERE {conditions}"));
    }
    // Three tables with the same key. The first one can filter both others, or only the next one.
    for left in [10, 100, 300, 600, 800, 900, 970] {
        let from = "FROM {events} e, {sessions} s, {users} u WHERE e.session = s.id AND e.\"user\" = s.\"user\" AND s.\"user\" = u.id";
        add(format!("the same key, {left} of 1000 users left"), format!("SELECT count(*), sum(v) {from} AND u.kind < {left}"));
        add(format!("the same key, {left} of 1000 users left, and half of the sessions"), format!("SELECT count(*), sum(v), sum(w) {from} AND u.kind < {left} AND s.kind < 500"));
    }
    // A table that filters another one, although something else looks it up. In real life, that's like customers and suppliers from the same
    // country.
    for groups in [1, 5, 10, 14, 16, 17, 18, 19] {
        let from = "FROM {facts} f, {a} a, {b} b, {c} c WHERE f.a = a.id AND f.b = b.id AND a.kind = c.id AND b.c = c.id";
        add(format!("a filter from elsewhere, {groups} of 20 left"), format!("SELECT count(*), sum(v), sum(price) {from} AND c.\"group\" < {groups}"));
    }
    // The same without the first table, which leaves two keys between them.
    for (sessions, users) in [(20, 500), (500, 20), (300, 300), (900, 900)] {
        let sql = format!("SELECT count(*), sum(v), sum(w) FROM {{events}} e, {{sessions}} s, {{users}} u WHERE e.session = s.id AND e.\"user\" = u.id AND s.kind < {sessions} AND u.kind < {users}");
        add(format!("two keys, {sessions} of 1000 sessions and {users} of 1000 users left"), sql);
    }
    queries
}

fn synthetic() -> Vec<Query> {
    let folder = data().join("bench/orders");
    fs::create_dir_all(&folder).unwrap();
    for (name, sql) in TABLES {
        let file = folder.join(format!("{name}.parquet"));
        if !file.exists() {
            let sql = format!("COPY ({sql}) TO '{}' (FORMAT parquet)", file.display());
            assert!(Command::new("duckdb").args(["-no-agent", "-c", &sql]).status().unwrap().success());
        }
    }
    let fixed = SYNTHETIC.iter().map(|(name, sql)| (name.to_string(), sql.to_string()));
    fixed.chain(varied()).map(|(name, sql)| Query { name: format!("synthetic/{name}"), sql: over_files(&sql, &folder) }).collect()
}

/// What the rules are called with, so that one engine can use many of them.
#[derive(Clone)]
struct Switch {
    /// Gets the number of the join in the query.
    rule: Arc<Mutex<RuleOf>>,
    /// The joins of the last query, as far as they have started.
    seen: Arc<Mutex<Vec<Started>>>,
}

type RuleOf = Arc<dyn Fn(usize) -> JoinRule + Send + Sync>;

/// A join, with what was measured when it started.
#[derive(Clone)]
struct Started {
    work: Duration,
    time: Instant,
    joined: JoinedRows,
    stages: Vec<Stage>,
    /// How many rows the tables have that were stored.
    rows: Vec<usize>,
}

/// How often to run the usual order and the best others, once all of them are known.
const ROUNDS: usize = 5;

/// A join, from when it starts to when the next one does, or to the end of the query. So this includes what comes after it, which is the same
/// in every order.
#[derive(Clone)]
struct Run {
    /// How long all threads together were busy. It depends far less on what else is running than the time that has passed.
    work: Duration,
    time: Duration,
    stages: Vec<Stage>,
    /// How many rows each stored table has, and what all lookups together did.
    rows: Vec<usize>,
    joined: JoinedRows,
}

impl Run {
    /// What the order costs, whatever the engine looks like. Storing a row takes several times as long as looking one up.
    fn cost(&self) -> f64 {
        (4 * self.joined.stored + self.joined.looked_up) as f64
    }

    /// For example, `1:200 2+1:5000 0+2~1`, where the first table is stored with 200 rows, the next one looks it up, and the last one
    /// also filters by the first.
    fn describe(&self) -> String {
        let list = |tables: &[usize], before: &str| tables.iter().map(|table| format!("{before}{table}")).collect::<String>();
        let stage = |(i, stage): (usize, &Stage)| {
            let rows = self.rows.get(i).map_or(String::new(), |rows| format!(":{rows}"));
            let marks = stage.marks.map_or(String::new(), |table| format!("^{table}"));
            format!("{}{}{}{marks}{rows}", stage.table, list(&stage.lookups, "+"), list(&stage.filters, "~"))
        };
        self.stages.iter().enumerate().map(stage).collect::<Vec<_>>().join(" ")
    }
}

/// The joins of a query that were done, and why it stopped if it did.
type Joins = (Vec<Run>, Option<Error>);

impl Switch {
    fn new(rule: RuleOf) -> Self {
        Switch { rule: Arc::new(Mutex::new(rule)), seen: Default::default() }
    }

    fn rule(&self) -> JoinRule {
        let switch = self.clone();
        Arc::new(move |joins, finished, estimates| {
            if finished.is_empty() {
                let new = Started { work: work(), time: Instant::now(), joined: JoinedRows::so_far(), stages: vec![], rows: vec![] };
                switch.seen.lock().unwrap().push(new);
            }
            let number = switch.seen.lock().unwrap().len() - 1;
            let rule = switch.rule.lock().unwrap()(number);
            let stages = rule(joins, finished, estimates);
            let done = finished.iter().map(|finished| finished.stage.clone());
            let of = &mut switch.seen.lock().unwrap()[number];
            (of.stages, of.rows) = (done.chain(stages.clone()).collect(), finished.iter().map(|finished| finished.rows).collect());
            stages
        })
    }

    /// Runs a query. It stops if it takes longer than this, or needs too much memory.
    fn run(&self, engine: &Engine, sql: &str, rule: &RuleOf, most: Duration) -> Joins {
        *self.rule.lock().unwrap() = rule.clone();
        self.seen.lock().unwrap().clear();
        let cancel = Cancel::new();
        let (done, wait) = channel::<()>();
        std::thread::scope(|scope| {
            let cancel = &cancel;
            scope.spawn(move || {
                if wait.recv_timeout(most) == Err(RecvTimeoutError::Timeout) {
                    cancel.cancel();
                }
            });
            let result = engine.query_with(sql, cancel);
            let end = Started { work: work(), time: Instant::now(), joined: JoinedRows::so_far(), stages: vec![], rows: vec![] };
            drop(done);
            let mut seen = std::mem::take(&mut *self.seen.lock().unwrap());
            if result.is_ok() {
                seen.push(end);
            }
            let runs = seen.windows(2).map(|joins| {
                let [Started { work, time, joined, stages, rows }, next] = joins else { unreachable!("they are pairs") };
                Run { work: next.work - *work, time: next.time - *time, stages: stages.clone(), rows: rows.clone(), joined: next.joined.since(*joined) }
            });
            (runs.collect(), result.err())
        })
    }
}

/// How long all threads of this process were busy so far.
fn work() -> Duration {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Waits for its turn, which ends when the file is dropped.
fn take_turn(lock: &str) -> fs::File {
    // Whoever is waiting should get it first.
    std::thread::sleep(Duration::from_millis(500));
    let file = fs::File::open(lock).expect("the file for the lock exists");
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    file
}

/// The same stages again, for each join of a query. The usual ones for those that aren't in there.
fn fixed(stages: Vec<Vec<Stage>>) -> RuleOf {
    Arc::new(move |number| match stages.get(number).cloned() {
        Some(stages) => Arc::new(move |_, finished, _| stages[finished.len()..].to_vec()),
        None => JoinOptions::default().rule,
    })
}

fn main() {
    use_large_regions();
    let wanted: Vec<String> = std::env::args().skip(1).filter(|arg| !arg.starts_with("--")).collect();
    let random: u64 = std::env::var("ORDERS").map_or(12, |count| count.parse().unwrap());
    let queries = tpch().into_iter().chain(synthetic()).chain(tpcds()).chain(job());
    let queries: Vec<Query> = queries.filter(|query| wanted.is_empty() || wanted.iter().any(|part| query.name.contains(part))).collect();
    let usual: RuleOf = Arc::new(|_| JoinOptions::default().rule);
    let switch = Switch::new(usual.clone());
    // Some of the random orders would use all that there is. One that needs more than this counts as too slow.
    let query_memory = 3 << 29;
    let mut engine = Engine::new(Options { joins: JoinOptions { rule: switch.rule(), ..Default::default() }, query_memory, ..Default::default() }).with_format(parquet::ParquetFormat::default());
    add_tpcds(&mut engine);

    let mut results = vec![];
    println!("query\tms\twithout estimates\tbest\tratio\twork ms\twithout estimates\tbest\tratio\tstored\tlooked up\tratio\tof\tour order\tbest order\tfewest rows");
    let lock = std::env::var("LOCK").ok();
    for Query { name, sql } in &queries {
        let _turn = lock.as_ref().map(|lock| take_turn(lock));
        let long = Duration::from_secs(20);
        let whole = |rule: &RuleOf| match switch.run(&engine, sql, rule, long) {
            (runs, None) => Some(runs),
            // Some of it isn't supported.
            (_, Some(Error::Compiler(_))) if name.starts_with("tpcds") => None,
            (_, Some(error @ Error::QueryMemory(_))) => {
                println!("{name}: {error}");
                None
            }
            (_, Some(error)) => panic!("{sql}: {error}"),
        };
        // The first run also reads the files into memory.
        let Some(ours) = (0..2).filter_map(|_| whole(&usual)).min_by_key(|runs| runs.iter().map(|run| run.time).sum::<Duration>()).filter(|runs| !runs.is_empty()) else { continue };
        let all = |runs: &[Run]| runs.iter().map(|run| run.time).sum::<Duration>();
        let (mut others, mut best): (Vec<Vec<Run>>, Duration) = (vec![vec![]; ours.len()], all(&ours));
        let tables = if random > 0 { ours.iter().map(|run| run.stages.len()).max().unwrap() } else { 0 };
        let rules = (0..tables).map(with_last).chain((0..random).map(random_rule));
        for rule in rules {
            let (runs, error) = switch.run(&engine, sql, &(Arc::new(move |_| rule.clone()) as RuleOf), best * 2 + Duration::from_millis(20));
            if error.is_none() {
                best = best.min(all(&runs));
            }
            runs.into_iter().zip(&mut others).for_each(|(run, others)| others.push(run));
        }
        let tried: Vec<usize> = others.iter().map(|others| others.len()).collect();
        let fewest: Vec<Run> = ours.iter().zip(&others).map(|(ours, others)| others.iter().chain([ours]).min_by(|a, b| a.cost().total_cmp(&b.cost())).unwrap().clone()).collect();
        for (ours, others) in ours.iter().zip(&mut others) {
            others.retain(|run| run.stages != ours.stages);
            others.sort_by_key(|run| run.work);
            others.truncate(3);
        }
        // Then the best ones take turns, because other programs can make everything slower for a while. None of these needs estimates. The best
        // ones of all joins run together, and so on.
        let same: Vec<Vec<Stage>> = ours.iter().map(|run| run.stages.clone()).collect();
        let place = |place: usize| others.iter().zip(&same).map(|(others, same)| others.get(place).map_or(same.clone(), |run| run.stages.clone())).collect::<Vec<_>>();
        let stages: Vec<Vec<Vec<Stage>>> = [same.clone()].into_iter().chain((0..others.iter().map(|others| others.len()).max().unwrap()).map(place)).collect();
        let rules: Vec<RuleOf> = [usual.clone()].into_iter().chain(stages.iter().cloned().map(fixed)).collect();
        // For each rule, the joins with their best times.
        let mut runs: Vec<Vec<Run>> = vec![vec![]; rules.len()];
        for _ in 0..ROUNDS {
            for (rule, best) in rules.iter().zip(&mut runs) {
                let Some(new) = whole(rule) else { continue };
                if best.is_empty() {
                    *best = new;
                    continue;
                }
                for (best, new) in best.iter_mut().zip(new) {
                    (best.work, best.time) = (best.work.min(new.work), best.time.min(new.time));
                }
            }
        }
        runs.retain(|runs| !runs.is_empty());
        for (number, ours) in ours.iter().enumerate() {
            let runs: Vec<&Run> = runs.iter().map(|runs| &runs[number]).collect();
            let best = *runs[1..].iter().min_by_key(|run| run.work).unwrap();
            let time = |of: fn(&Run) -> Duration| {
                let all = [runs[0], runs[1], runs[1..].iter().min_by_key(|run| of(run)).unwrap()].map(|run| of(run).as_secs_f64() * 1000.0);
                (format!("{:.1}\t{:.1}\t{:.1}\t{:.2}", all[0], all[1], all[2], all[0] / all[2]), all)
            };
            let ((times, _), (works, work)) = (time(|run| run.time), time(|run| run.work));
            let name = if same.len() > 1 { format!("{name}#{number}") } else { name.clone() };
            let describe = |run: &Run| if run.stages == runs[0].stages { "the same".into() } else { run.describe() };
            let JoinedRows { stored, looked_up, .. } = ours.joined;
            let rows = (ours.cost() + 1e4) / (fewest[number].cost() + 1e4);
            println!("{name}\t{times}\t{works}\t{stored}\t{looked_up}\t{rows:.2}\t{}\t{}\t{}\t{}", tried[number], runs[0].describe(), describe(best), describe(&fewest[number]));
            results.push((work[0] / work[2], work[0], work[2], name));
        }
    }
    results.sort_by(|a, b| a.0.total_cmp(&b.0));
    for benchmark in ["tpch", "synthetic", "tpcds", "job", ""] {
        let results: Vec<_> = results.iter().filter(|(.., name)| name.starts_with(benchmark)).collect();
        if results.is_empty() {
            continue;
        }
        let sum = |of: fn(&(f64, f64, f64, String)) -> f64| results.iter().map(|result| of(result)).sum::<f64>();
        // A difference of less than this can be anything.
        let above = results.iter().filter(|result| result.0 > 1.5 && result.1 - result.2 > 1.0).count();
        let name = if benchmark.is_empty() { "all" } else { benchmark };
        println!("\n{name}: {} joins, {:.0} ms of work in our order, and {:.0} in the best one ({:.2}x). {above} take more than 1.5 times as much, and at least 1 ms more.", results.len(), sum(|result| result.1), sum(|result| result.2), sum(|result| result.1) / sum(|result| result.2));
        let last = results[results.len() - 1];
        println!("Median {:.2}, 9 of 10 below {:.2}, worst {:.2} ({}).", results[results.len() / 2].0, results[results.len() * 9 / 10].0, last.0, last.3);
    }
}
