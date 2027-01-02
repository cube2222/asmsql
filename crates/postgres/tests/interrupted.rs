//! What happens on the server at Ctrl-C. This needs a process of its own, whose first thread calls [`clean_up_at_signals`], so it isn't one of the usual tests.

mod common;

use common::{Postgres, ask, open, until, value};
use postgres::Postgres as Source;
use runtime::{Cancel, Engine, Options, clean_up_at_signals};
use std::{
    os::unix::process::{CommandExt, ExitStatusExt},
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;

/// A process with a query. It never outlives the test, whatever happens.
struct Running(Child);

impl Running {
    fn start(sql: &str) -> Running {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["query", sql]);
        // If a shell has started the tests in the background, Ctrl-C is ignored in all of its processes.
        unsafe {
            command.pre_exec(|| {
                [libc::SIGINT, libc::SIGTERM].into_iter().for_each(|signal| _ = libc::signal(signal, libc::SIG_DFL));
                Ok(())
            });
        }
        Running(command.spawn().unwrap())
    }

    /// How it ends, which has to be soon.
    fn wait(&mut self, what: &str) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{what}: it goes on");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Only if it's still there.
        _ = self.0.kill();
        _ = self.0.wait();
    }
}

fn main() {
    if let [_, ask, sql] = &std::env::args().collect::<Vec<_>>()[..] && ask == "query" {
        clean_up_at_signals(|_| false);
        let result = Engine::new(Options::default()).with_source(Source::default()).run_all(sql, &Cancel::new(), |_| {});
        println!("went on after the query: {:?}", result.map_err(|error| error.to_string()));
        return;
    }
    let Some(server) = Postgres::start("ssl = off", |_| {}) else { return };
    let (runtime, url) = (Runtime::new().unwrap(), server.url("trusted"));
    runtime.block_on(async {
        let mut connection = open(&url).await;
        for sql in [
            "CREATE TABLE large AS SELECT n AS id, repeat('x', 200) AS filler FROM generate_series(1, 1000000) AS s(n)",
            // Nothing comes for a long time.
            "CREATE VIEW silent AS SELECT id, pg_sleep(1000)::text AS nothing FROM large",
            // It calculates for a long time, and returns a row now and then.
            "CREATE VIEW busy AS SELECT a.id FROM large AS a, large AS b WHERE a.id = b.id * 1000 + a.id % 3 OR sqrt(a.id::float8 * b.id) < 0",
        ] {
            ask(&mut connection, sql).await.unwrap();
        }
        let ours = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'asmsql'";
        for sql in [
            "SELECT max(nothing) FROM pg.public.silent",
            "SELECT count(*) FROM pg.public.busy",
            // This has read everything soon, and then takes long on our side.
            "SELECT count(*) FROM pg.public.large AS a JOIN pg.public.large AS b ON a.id % 200 = b.id % 200 WHERE a.filler || b.id <> b.filler || a.id",
            "COPY (SELECT * FROM pg.public.silent) TO '/dev/null' (FORMAT csv)",
        ] {
            for signal in [libc::SIGINT, libc::SIGTERM] {
                let mut child = Running::start(&format!("ATTACH '{url}' AS pg; {sql}"));
                until("the query should run", async || value(&mut connection, &format!("{ours} AND state = 'active'")).await != "0").await;
                std::thread::sleep(Duration::from_millis(200));
                let start = Instant::now();
                assert_eq!(unsafe { libc::kill(child.0.id() as i32, signal) }, 0);
                let status = child.wait(sql);
                let took = start.elapsed();
                // As any other program that ends because of it.
                assert_eq!(status.signal(), Some(signal), "{sql}: {status}");
                assert!(took < Duration::from_secs(3), "{sql}: {took:?}");
                // We've left without waiting for the last answer.
                until("the server should stop", async || value(&mut connection, ours).await == "0").await;
                assert!(start.elapsed() < Duration::from_secs(3), "{sql}: the server was busy for {:?}", start.elapsed());
                println!("{sql}: gone after {took:?}");
            }
        }
    });
    println!("test interrupted ... ok");
}
