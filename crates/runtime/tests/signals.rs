//! What happens to a source at Ctrl-C. This needs a process of its own, whose first thread calls [`clean_up_at_signals`], so it isn't one of the usual tests.

use extension::{Asked, BoxFuture, GivenOption, Listed, NeededFiles, PassOn, Part, ReadWith, Reader, Reading, Result, Schema, Source, SourceKind, SourceNames, Table, Thread, Type, WrongOption, Zone};
use futures_util::{StreamExt, stream};
use runtime::{Cancel, Engine, Options, clean_up_at_signals};
use std::{
    io::{BufRead, BufReader},
    os::unix::process::{CommandExt, ExitStatusExt},
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

/// After this time, a child is stuck and gets killed. Otherwise, the test would wait forever.
const LONGEST: Duration = Duration::from_secs(20);

/// A server that never answers.
struct Silent;

impl SourceKind for Silent {
    fn names(&self) -> &'static SourceNames {
        &SourceNames { schemes: &["silent"], options: &[], query: None }
    }

    fn check(&self, _: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Ok(())
    }

    fn attach(&self, _: &str, _: &[GivenOption]) -> Result<Arc<dyn Source>> {
        Ok(Arc::new(Silent))
    }
}

impl Source for Silent {
    fn open(self: Arc<Self>, asked: Vec<Asked>, _: Zone) -> BoxFuture<Result<Vec<Arc<dyn Table>>>> {
        Box::pin(async move { Ok(asked.iter().map(|_| Arc::new(Silent) as _).collect()) })
    }

    fn tables(self: Arc<Self>) -> BoxFuture<Result<Vec<Listed>>> {
        unreachable!("nobody asks for them")
    }

    fn finish(self: Arc<Self>) -> BoxFuture<()> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            println!("finished");
        })
    }
}

impl Table for Silent {
    fn schema(&self) -> Schema {
        Schema::unknown([("a".to_string(), Type::Int64)])
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        println!("reading");
        Reading::new(None, stream::pending().boxed(), Silent, &with)
    }
}

impl Reader for Silent {
    fn run(&self, _: Part, _: Thread, _: &mut dyn PassOn) -> Result<()> {
        unreachable!("there are no parts")
    }
}

fn main() {
    if std::env::args().nth(1).is_some_and(|arg| arg == "query") {
        clean_up_at_signals(|_| false);
        let engine = Engine::new(Options::default()).with_source(Silent);
        let mut session = engine.session();
        let scripts = if std::env::args().nth(2).is_some() { vec!["ATTACH 'silent://x' AS s", "SELECT sum(a) FROM s.t"] } else { vec!["ATTACH 'silent://x' AS s; SELECT sum(a) FROM s.t"] };
        let result = scripts.into_iter().try_for_each(|sql| session.run(sql, &Cancel::new(), |_| {}));
        println!("went on after the query: {:?}", result.map_err(|error| error.to_string()));
        return;
    }
    // The second time, something was attached by a script before.
    for (signal, args) in [(libc::SIGINT, &["query"][..]), (libc::SIGTERM, &["query", "later"])] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        // If a shell has started this test in the background, Ctrl-C is ignored, and `clean_up_at_signals` leaves it like that.
        unsafe {
            command.pre_exec(move || {
                libc::signal(signal, libc::SIG_DFL);
                Ok(())
            })
        };
        let mut child = command.args(args).stdout(Stdio::piped()).spawn().unwrap();
        let id = child.id() as i32;
        let (done, is_done) = mpsc::channel::<()>();
        let limit = thread::spawn(move || {
            if is_done.recv_timeout(LONGEST) == Err(mpsc::RecvTimeoutError::Timeout) {
                unsafe { libc::kill(id, libc::SIGKILL) };
            }
        });
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines().map(|line| line.unwrap());
        let first = lines.next();
        let start = Instant::now();
        unsafe { libc::kill(id, signal) };
        let rest: Vec<String> = lines.collect();
        // It still ends like any other program at this signal.
        let ended_by = child.wait().unwrap().signal();
        let time = start.elapsed();
        drop(done);
        limit.join().unwrap();
        assert_eq!((first.as_deref(), rest, ended_by), (Some("reading"), vec!["finished".to_string()], Some(signal)));
        assert!(time < Duration::from_secs(3), "{time:?}");
    }
    println!("test signals ... ok");
}
