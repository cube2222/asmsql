//! Compares the order in which the tables of a join are read with other orders, to see how far it is from the best one.
//!
//! ```sh
//! cargo bench -p cli --bench orders                  # all queries: TPC-H, the Join Order Benchmark, and synthetic ones
//! cargo bench -p cli --bench orders -- tpch job/1    # only those with one of these in their name
//! ORDERS=50 cargo bench -p cli --bench orders        # tries 50 random orders for each query, instead of 12
//! ORDERS=0 cargo bench -p cli --bench orders         # tries no others, which takes far less time
//! ```
//!
//! It tries every table as the last one, and some random orders. Those that take much longer than the usual one are stopped.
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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().expect("see poc/README.md")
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

/// Tables where good estimates are hard: some keys are far more common than others, columns depend on each other, and similar values
/// are close together.
const TABLES: [(&str, &str); 6] = [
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
    SYNTHETIC.iter().map(|(name, sql)| Query { name: format!("synthetic/{name}"), sql: over_files(sql, &folder) }).collect()
}

/// What the rules are called with, so that one engine can use many of them.
#[derive(Clone)]
struct Switch {
    rule: Arc<Mutex<JoinRule>>,
    /// The stages of the last query, and how many rows the tables have that were stored.
    seen: Arc<Mutex<(Vec<Stage>, Vec<usize>)>>,
}

/// How often to run the usual order and the best others, once all of them are known.
const ROUNDS: usize = 5;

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
            format!("{}{}{}{rows}", stage.table, list(&stage.lookups, "+"), list(&stage.filters, "~"))
        };
        self.stages.iter().enumerate().map(stage).collect::<Vec<_>>().join(" ")
    }
}

impl Switch {
    fn new(rule: JoinRule) -> Self {
        Switch { rule: Arc::new(Mutex::new(rule)), seen: Default::default() }
    }

    fn rule(&self) -> JoinRule {
        let switch = self.clone();
        Arc::new(move |joins, finished, estimates| {
            let rule = switch.rule.lock().unwrap().clone();
            let stages = rule(joins, finished, estimates);
            let done = finished.iter().map(|finished| finished.stage.clone());
            *switch.seen.lock().unwrap() = (done.chain(stages.clone()).collect(), finished.iter().map(|finished| finished.rows).collect());
            stages
        })
    }

    /// Runs a query. Fails if it takes longer than this, or needs too much memory.
    fn run(&self, engine: &Engine, sql: &str, rule: &JoinRule, most: Duration) -> Result<Run, Error> {
        *self.rule.lock().unwrap() = rule.clone();
        let cancel = Cancel::new();
        let (done, wait) = channel::<()>();
        std::thread::scope(|scope| {
            let cancel = &cancel;
            scope.spawn(move || {
                if wait.recv_timeout(most) == Err(RecvTimeoutError::Timeout) {
                    cancel.cancel();
                }
            });
            let (start, before) = (Instant::now(), work());
            let result = engine.query_with(sql, cancel);
            let (time, work) = (start.elapsed(), work() - before);
            drop(done);
            match result {
                Ok(result) => {
                    let (stages, rows) = self.seen.lock().unwrap().clone();
                    Ok(Run { work, time, stages, rows, joined: result.joined })
                }
                Err(error @ (Error::Cancelled | Error::QueryMemory(_))) => Err(error),
                Err(error) => panic!("{sql}: {error}"),
            }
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

/// The same stages again.
fn fixed(stages: Vec<Stage>) -> JoinRule {
    Arc::new(move |_, finished, _| stages[finished.len()..].to_vec())
}

fn main() {
    use_large_regions();
    let wanted: Vec<String> = std::env::args().skip(1).filter(|arg| !arg.starts_with("--")).collect();
    let random: u64 = std::env::var("ORDERS").map_or(12, |count| count.parse().unwrap());
    let queries = tpch().into_iter().chain(synthetic()).chain(job());
    let queries: Vec<Query> = queries.filter(|query| wanted.is_empty() || wanted.iter().any(|part| query.name.contains(part))).collect();
    let usual = JoinOptions::default().rule;
    let switch = Switch::new(usual.clone());
    let engine = Engine::new(Options { joins: JoinOptions { rule: switch.rule(), ..Default::default() }, ..Default::default() });

    let mut results = vec![];
    println!("query\tms\twithout estimates\tbest\tratio\twork ms\twithout estimates\tbest\tratio\tstored\tlooked up\tratio\tof\tour order\tbest order\tfewest rows");
    let lock = std::env::var("LOCK").ok();
    for Query { name, sql } in &queries {
        let _turn = lock.as_ref().map(|lock| take_turn(lock));
        let long = Duration::from_secs(20);
        // The first run also reads the files into memory.
        let ours = (0..2).map(|_| switch.run(&engine, sql, &usual, long).expect("the usual order takes less than 20 seconds")).min_by_key(|run| run.time).unwrap();
        let mut others: Vec<Run> = vec![];
        let tables = if random > 0 { ours.stages.len() } else { 0 };
        let rules = (0..tables).map(with_last).chain((0..random).map(random_rule));
        for rule in rules {
            let best = others.iter().map(|run| run.time).fold(ours.time, Duration::min);
            others.extend(switch.run(&engine, sql, &rule, best * 2 + Duration::from_millis(20)));
        }
        let tried = others.len();
        let fewest = others.iter().map(Run::cost).fold(ours.cost(), f64::min);
        let rows = (ours.cost() + 1e4) / (fewest + 1e4);
        let JoinedRows { stored, looked_up } = ours.joined;
        let cheapest = others.iter().min_by(|a, b| a.cost().total_cmp(&b.cost())).filter(|run| run.cost() < ours.cost()).map_or("the same".into(), Run::describe);
        others.retain(|run| run.stages != ours.stages);
        others.sort_by_key(|run| run.work);
        others.truncate(3);
        // Then the best ones take turns, because other programs can make everything slower for a while. None of these needs estimates.
        let again = |run: Run| (fixed(run.stages.clone()), Run { work: Duration::MAX, time: Duration::MAX, ..run });
        let same = Run { stages: ours.stages.clone(), rows: ours.rows.clone(), ..ours };
        let mut runs = vec![(usual.clone(), Run { work: Duration::MAX, time: Duration::MAX, ..ours }), again(same)];
        runs.extend(others.into_iter().map(again));
        for _ in 0..ROUNDS {
            for (rule, best) in &mut runs {
                let start = Instant::now();
                match switch.run(&engine, sql, rule, long) {
                    Ok(run) => (best.work, best.time) = (best.work.min(run.work), best.time.min(run.time)),
                    // That has worked before.
                    Err(error) => println!("{name}: {error} after {:.1?}: {:?}, so far {:?}", start.elapsed(), best.describe(), switch.seen.lock().unwrap()),
                }
            }
        }
        let runs: Vec<Run> = runs.into_iter().map(|(_, run)| run).collect();
        let best = runs[1..].iter().min_by_key(|run| run.work).unwrap();
        let time = |of: fn(&Run) -> Duration| {
            let all = [&runs[0], &runs[1], runs[1..].iter().min_by_key(|run| of(run)).unwrap()].map(|run| of(run).as_secs_f64() * 1000.0);
            (format!("{:.1}\t{:.1}\t{:.1}\t{:.2}", all[0], all[1], all[2], all[0] / all[2]), all)
        };
        let ((times, _), (works, work)) = (time(|run| run.time), time(|run| run.work));
        let best = if best.stages == runs[0].stages { "the same".into() } else { best.describe() };
        println!("{name}\t{times}\t{works}\t{stored}\t{looked_up}\t{rows:.2}\t{tried}\t{}\t{best}\t{cheapest}", runs[0].describe());
        results.push((work[0] / work[2], work[0], work[2], name));
    }
    results.sort_by(|a, b| a.0.total_cmp(&b.0));
    let sum = |of: fn(&(f64, f64, f64, &String)) -> f64| results.iter().map(of).sum::<f64>();
    let above = results.iter().filter(|result| result.0 > 1.5).count();
    println!("\n{} queries: {:.0} ms of work in our order, and {:.0} in the best one. {above} take more than 1.5 times as much.", results.len(), sum(|result| result.1), sum(|result| result.2));
    println!("Median {:.2}, 9 of 10 below {:.2}, worst {:.2} ({}).", results[results.len() / 2].0, results[results.len() * 9 / 10].0, results[results.len() - 1].0, results[results.len() - 1].3);
}
