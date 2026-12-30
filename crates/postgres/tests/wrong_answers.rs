//! Servers that do something wrong. None of these is real, so this works everywhere.

mod common;

use common::{connect, message, read_some, settings};
use postgres::{Connection, Error, Event, Query, Result, Server};
use std::{alloc::{GlobalAlloc, Layout, System}, cell::Cell, path::PathBuf, rc::Rc, time::Duration};
use tokio::{io::AsyncWriteExt, net::UnixListener, time::timeout};

/// Knows how much memory a thread uses, and what the most was. Each test runs in one of its own.
struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

thread_local! {
    static USED: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
}

fn count(bytes: isize) {
    _ = USED.try_with(|used| {
        let now = used.get().0 + bytes;
        used.set((now, used.get().1.max(now)));
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        unsafe { System.dealloc(pointer, layout) }
    }
}

/// Runs something, and returns how much more memory it has used at most.
async fn memory<T>(future: impl Future<Output = T>) -> (T, usize) {
    let before = USED.get().0;
    USED.set((before, before));
    let result = future.await;
    (result, (USED.get().1 - before) as usize)
}

/// Answers each piece that comes with the next of these, and then closes the connection. Also if nothing comes for a while, because then both sides wait.
struct Script {
    folder: PathBuf,
    url: String,
}

impl Script {
    fn start(name: &str, answers: Vec<Vec<u8>>) -> Script {
        Script::with(name, async move |mut stream| {
            for answer in answers {
                if timeout(Duration::from_millis(10), read_some(&mut stream)).await.is_ok_and(|bytes| bytes.is_empty()) || stream.write_all(&answer).await.is_err() {
                    return;
                }
            }
        })
    }

    /// `serve` gets each connection.
    fn with(name: &str, serve: impl AsyncFnOnce(tokio::net::UnixStream) + 'static) -> Script {
        let folder = std::env::temp_dir().join(format!("pg-broken-{name}-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let listener = UnixListener::bind(folder.join(".s.PGSQL.5432")).unwrap();
        tokio::task::spawn_local(async move { serve(listener.accept().await.unwrap().0).await });
        let url = format!("postgres://anna:hunter2@/x?connect_timeout=20&host={}", folder.display());
        Script { folder, url }
    }

    async fn open(&self) -> Result<Connection> {
        connect(&self.url).await
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// The server lets us in.
fn accepted() -> Vec<u8> {
    [message(b'R', &[0; 4]), message(b'S', b"server_version\x0018.1\0"), message(b'K', &[0, 0, 0, 7, 1, 2, 3, 4]), message(b'Z', b"I")].concat()
}

fn authentication(kind: i32, rest: &[u8]) -> Vec<u8> {
    message(b'R', &[&kind.to_be_bytes(), rest].concat())
}

/// Two columns, both texts.
fn columns() -> Vec<u8> {
    let column = |name: &[u8]| [name, &[0; 7], &[0, 0, 0, 25, 255, 255, 255, 255, 255, 255, 0, 1]].concat();
    message(b'T', &[&[0, 2][..], &column(b"a"), &column(b"b")].concat())
}

fn row() -> Vec<u8> {
    message(b'D', b"\0\x02\0\0\0\x03abc\xff\xff\xff\xff")
}

/// Everything before the rows of a query.
fn started() -> Vec<u8> {
    [message(b'1', b""), message(b'2', b""), columns()].concat()
}

fn finished() -> Vec<u8> {
    [message(b'C', b"SELECT 2\0"), message(b'Z', b"I")].concat()
}

/// Logs in, runs a query, and reads its result.
async fn everything(script: &Script) -> Result<usize> {
    let mut connection = script.open().await?;
    connection.send(&[Query::new("SELECT a, b FROM x")])?;
    let table = connection.tables(1 << 20).await?.remove(0);
    Ok(table.rows.len())
}

async fn locally<T>(future: impl Future<Output = T>) -> T {
    tokio::task::LocalSet::new().run_until(future).await
}

#[tokio::test]
async fn wrong_messages() {
    locally(async {
        let ready = message(b'Z', b"I");
        let scram = || authentication(10, b"SCRAM-SHA-256\0\0");
        let query = |answer: &[&[u8]]| vec![accepted(), answer.concat()];
        let cases: Vec<(&str, Vec<Vec<u8>>, &str)> = vec![
            ("nothing", vec![], "it"),
            ("closed", vec![vec![]], "the server has closed it"),
            ("web", vec![b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec()], "has 1414811696 bytes, and the limit"),
            ("short", vec![b"R\0\0\0\x03".to_vec()], "the length of a message is wrong"),
            ("negative", vec![b"R\xff\xff\xff\xff".to_vec()], "the length of a message is wrong"),
            ("cut", vec![message(b'R', &[0; 3])], "a message ends too early"),
            ("long", vec![message(b'R', &[0; 5])], "a message is longer than what's in it"),
            ("early", vec![ready.clone()], "a message comes at the wrong time while logging in"),
            ("twice", vec![[authentication(0, b""), authentication(0, b"")].concat()], "lets us in before the login was over"),
            ("later", vec![[authentication(0, b""), authentication(3, b"")].concat()], "at the wrong time"),
            ("key", vec![[authentication(0, b""), message(b'K', &[0; 300])].concat()], "the key for cancelling"),
            ("kerberos", vec![authentication(7, b"")], "Kerberos"),
            ("unknown", vec![authentication(77, b"")], "with the number 77"),
            ("mechanisms", vec![authentication(10, b"SCRAM-SHA-512\0OTHER\0\0")], "any of them: SCRAM-SHA-512, OTHER"),
            ("unended", vec![authentication(10, b"SCRAM-SHA-256\0")], "a text in a message has no end"),
            // It has to prove that it knows the password as well.
            ("skipped", vec![scram(), authentication(0, b"")], "before the login was over"),
            ("skipped-more", vec![scram(), authentication(12, b"v=AAAA")], "at the wrong time"),
            ("nonce", vec![scram(), authentication(11, b"r=abcdefabcdefabcdefabcdef,s=AAAA,i=4096")], "for somebody else"),
            ("downgraded", vec![scram(), authentication(3, b"")], "at the wrong time"),
            ("row-first", query(&[&row()]), "`D` comes at the wrong time"),
            ("no-bind", query(&[&message(b'1', b""), &columns()]), "`T` comes at the wrong time"),
            ("counts", query(&[&started(), &message(b'D', b"\0\x03\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff")]), "another number of values"),
            ("no-count", query(&[&started(), &message(b'D', b"\0")]), "another number of values"),
            ("value-long", query(&[&started(), &message(b'D', b"\0\x02\0\0\0\x09abc\xff\xff\xff\xff"), &finished()]), "ends too early"),
            ("value-short", query(&[&started(), &message(b'D', b"\0\x02\0\0\0\x01abc\xff\xff\xff\xff"), &finished()]), "ends too early"),
            ("value-negative", query(&[&started(), &message(b'D', b"\0\x02\xff\xff\xff\xfe\xff\xff\xff\xff"), &finished()]), "negative length"),
            ("huge-row", query(&[&started(), b"D\x7f\xff\xff\xff"]), "the limit is 1073741824"),
            ("columns", query(&[&message(b'1', b""), &message(b'2', b""), &message(b'T', &[255, 255])]), "negative number of columns"),
            ("columns-missing", query(&[&message(b'1', b""), &message(b'2', b""), &message(b'T', &[127, 255])]), "has no end"),
            ("ready-early", query(&[&started(), &ready]), "`Z` comes at the wrong time"),
            ("status", query(&[&started(), &message(b'C', b"\0"), &message(b'Z', b"?")]), "no kind of transaction"),
            ("copy", query(&[&started(), &message(b'H', b"\0\0\0")]), "wants to copy something"),
            ("control", query(&[&[7, 0, 0, 0, 4]]), "`\\u{7}` comes at the wrong time"),
            ("cut-off", query(&[&started(), &row(), &row()[..9]]), "broke"),
        ];
        for (name, answers, expected) in cases {
            let is_nothing = answers.is_empty();
            let script = Script::start(name, answers);
            let error = everything(&script).await.err().unwrap_or_else(|| panic!("{name} works")).to_string();
            assert!((is_nothing || error.contains(expected)) && !error.contains("hunter2"), "{name}: {error}");
        }
        let script = Script::start("fine", vec![accepted(), [started(), row(), row(), finished()].concat()]);
        assert_eq!(everything(&script).await.unwrap(), 2);
        // It doesn't have to know every kind of message that a later version may ask for.
        let script = Script::start("older", vec![[message(b'v', &[0; 8]), accepted()].concat(), [started(), finished()].concat()]);
        assert_eq!(everything(&script).await.unwrap(), 0);
    }).await;
}

/// The password isn't sent to just anybody.
#[tokio::test]
async fn who_gets_the_password() {
    locally(async {
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        // An address of this machine that isn't only for itself. Without any network, there's nothing to test.
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        // Nothing is sent by this.
        let Some(address) = socket.connect("192.0.2.1:9").ok().and_then(|()| socket.local_addr().ok()).filter(|address| !address.ip().is_loopback()) else { return };
        let url = format!("postgres://anna:hunter2@{}:{}/x?sslmode=disable", address.ip(), listener.local_addr().unwrap().port());
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0; 1000];
            _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await;
            stream.write_all(&authentication(3, b"")).await.unwrap();
            tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await.unwrap()
        };
        let client = async { connect(&url).await.err().unwrap().to_string() };
        let (sent, error) = tokio::join!(server, client);
        assert!(sent == 0 && error.contains("the connection isn't encrypted"), "{sent}: {error}");
    }).await;
}

/// What something in between does with everything that comes together with a message for logging in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Single {
    Closes,
    Forgets,
}

/// Something in between only expects one message at a time while somebody logs in. Nobody else sends more, so that isn't wrong, and it has to work.
#[tokio::test]
async fn one_message_at_a_time() {
    locally(async {
        for (single, queries, expected) in [
            // Which connection is which: the first query comes together with the password, and then nobody tries that again.
            (Single::Closes, true, [2, 1, 1]),
            (Single::Forgets, true, [1, 1, 1]),
            // Only the second connection does something early.
            (Single::Closes, false, [1, 2, 1]),
            (Single::Forgets, false, [1, 2, 1]),
        ] {
            let count = Rc::new(Cell::new(0));
            let folder = std::env::temp_dir().join(format!("pg-broken-{single:?}-{queries}-{}", std::process::id()));
            _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).unwrap();
            let listener = UnixListener::bind(folder.join(".s.PGSQL.5432")).unwrap();
            let counter = count.clone();
            tokio::task::spawn_local(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    counter.set(counter.get() + 1);
                    tokio::task::spawn_local(async move {
                        // The first message has no kind.
                        let start = read_some(&mut stream).await;
                        let has_more = start.len() != i32::from_be_bytes(start[..4].try_into().unwrap()) as usize;
                        if has_more && single == Single::Closes {
                            return;
                        }
                        stream.write_all(&authentication(3, b"")).await.unwrap();
                        let password = read_some(&mut stream).await;
                        let expected = message(b'p', b"hunter2\0");
                        if !password.starts_with(&expected) || password != expected && single == Single::Closes {
                            return;
                        }
                        stream.write_all(&accepted()).await.unwrap();
                        // From here on, everything is answered: a query returns the first number in it, and `C` is there to find out whether something was lost.
                        loop {
                            let mut messages = &read_some(&mut stream).await[..];
                            if messages.is_empty() {
                                return;
                            }
                            while let [kind, a, b, c, d, rest @ ..] = messages {
                                let (content, others) = rest.split_at(i32::from_be_bytes([*a, *b, *c, *d]) as usize - 4);
                                messages = others;
                                let digit = content.iter().find(|byte| byte.is_ascii_digit()).copied().unwrap_or(b'?');
                                let answer = match kind {
                                    b'P' => [message(b'1', b""), message(b'2', b""), columns(), message(b'D', &[b"\0\x02\0\0\0\x01", &[digit][..], b"\xff\xff\xff\xff"].concat()), message(b'C', b"SELECT 1\0")].concat(),
                                    b'C' => message(b'3', b""),
                                    b'S' => message(b'Z', b"I"),
                                    _ => vec![],
                                };
                                stream.write_all(&answer).await.unwrap();
                            }
                        }
                    });
                }
            });
            let server = Server::new(settings(&format!("postgres://anna:hunter2@/x?host={}", folder.display()))).unwrap();
            for expected in expected {
                let before = count.get();
                let first = [Query::new("SELECT 5"), Query::new("SELECT 6")];
                let mut connection = server.connect(if queries { &first } else { &[] }).await.unwrap();
                connection.send(&[Query::new("SELECT 7")]).unwrap();
                let mut results = vec![];
                while !connection.is_idle() {
                    results.extend(connection.tables(1000).await.unwrap().into_iter().map(|table| table.rows[0][0].clone().unwrap()[0]));
                }
                assert_eq!((&results[..], count.get() - before), (if queries { &b"567"[..] } else { b"7" }, expected), "{single:?}, {queries}");
            }
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }).await;
}

/// Whatever a server sends, and however much of it, there's a limit for the memory.
#[tokio::test]
async fn endless_messages() {
    locally(async {
        let notice = message(b'N', &[b"M", &vec![b'x'; 10_000][..], b"\0\0"].concat());
        let parameter = |number: usize| message(b'S', format!("name{number}\0{}\0", "x".repeat(1000)).as_bytes());
        let repeated = |bytes: Vec<u8>, count: usize| async move |mut stream: tokio::net::UnixStream| {
            read_some(&mut stream).await;
            for _ in 0..count {
                if stream.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        };
        let script = Script::with("notices", repeated(notice.clone(), 1_000_000));
        let (error, used) = memory(everything(&script)).await;
        assert!(error.unwrap_err().to_string().contains("logging in never ends") && used < 2 << 20, "{used}");
        let script = Script::with("parameters", repeated((0..10).flat_map(parameter).collect(), 1_000_000));
        let (error, used) = memory(everything(&script)).await;
        assert!(error.is_err() && used < 2 << 20, "{used}");

        // After that, it can take as long as it wants, for example while it waits for something. But it doesn't add up.
        let script = Script::with("later", async move |mut stream| {
            read_some(&mut stream).await;
            stream.write_all(&accepted()).await.unwrap();
            read_some(&mut stream).await;
            for number in 0..10_000 {
                stream.write_all(&[parameter(number), notice.clone()].concat()).await.unwrap();
            }
            stream.write_all(&[started(), row(), row(), finished()].concat()).await.unwrap();
        });
        let (count, used) = memory(everything(&script)).await;
        assert!(count.unwrap() == 2 && used < 2 << 20, "{used}");

        // A row that says it's long only gets memory for what's there.
        let script = Script::start("promised", vec![accepted(), [started(), b"D\x30\0\0\0\0\x02\x2f\0\0\0".to_vec(), vec![b'x'; 1_000_000]].concat()]);
        let (error, used) = memory(everything(&script)).await;
        assert!(matches!(error, Err(Error::Lost(_))) && used < 6 << 20, "{used}");
        // Empty rows take time, and no memory.
        let script = Script::with("rows", async move |mut stream| {
            read_some(&mut stream).await;
            stream.write_all(&accepted()).await.unwrap();
            read_some(&mut stream).await;
            stream.write_all(&started()).await.unwrap();
            let rows = row().repeat(1000);
            while stream.write_all(&rows).await.is_ok() {}
        });
        let mut connection = script.open().await.unwrap();
        connection.send(&[Query::new("SELECT 1")]).unwrap();
        let (count, used) = memory(async {
            let mut count = 0;
            while count < 5_000_000 {
                if let Event::Rows(rows) = connection.next().await.unwrap() {
                    count += rows.len();
                }
            }
            count
        }).await;
        assert!(count >= 5_000_000 && used < 2 << 20, "{used}");
    }).await;
}

/// Changes some bytes in answers that were right. The result is an error or something else, but it never takes long, needs much memory, or panics.
#[tokio::test]
async fn random_answers() {
    locally(async {
        let error = message(b'E', b"SERROR\0VERROR\0C22012\0Mdivision by zero\0P5\0\0");
        let right = [
            vec![accepted(), [started(), row(), row(), finished()].concat()],
            vec![accepted(), [started(), row(), error.clone(), message(b'Z', b"E")].concat()],
            vec![authentication(5, &[1, 2, 3, 4]), accepted(), [started(), finished()].concat()],
            vec![authentication(10, b"SCRAM-SHA-256\0SCRAM-SHA-256-PLUS\0\0"), authentication(11, b"r=abc,s=AAAA,i=4096"), authentication(12, b"v=AAAA"), accepted()],
            vec![[message(b'N', b"SNOTICE\0Msomething\0\0"), message(b'v', &[0, 3, 0, 0, 0, 0, 0, 0])].concat(), accepted(), error],
        ];
        let (mut state, mut fine) = (1, 0);
        for number in 0..3000 {
            let mut random = |below: usize| (random::next(&mut state) % below.max(1) as u64) as usize;
            let mut answers = right[random(right.len())].clone();
            for _ in 0..1 + random(3) {
                let answer = random(answers.len());
                let answer = &mut answers[answer];
                let at = random(answer.len());
                match random(6) {
                    _ if answer.is_empty() => {}
                    0 => answer[at] = random(256) as u8,
                    1 => answer[at] ^= 1 << random(8),
                    2 => answer.truncate(at),
                    3 => _ = answer.remove(at),
                    4 => {
                        let end = at + random(answer.len() - at);
                        let copy = answer[at..end].to_vec();
                        let place = random(answer.len());
                        answer.splice(place..place, copy);
                    }
                    _ => {
                        let value = [i32::MAX, i32::MIN, -1, 0, 3, 4, 1 << 20, 1 << 30][random(8)].to_be_bytes();
                        answer.iter_mut().skip(at).zip(value).for_each(|(byte, value)| *byte = value);
                    }
                }
            }
            let copy = answers.clone();
            let script = Script::start("random", answers);
            let (result, used) = memory(timeout(Duration::from_secs(10), everything(&script))).await;
            let result = result.unwrap_or_else(|_| panic!("number {number} takes too long: {copy:?}"));
            assert!(used < 3 << 20, "number {number} took {used} bytes: {copy:?}");
            fine += result.is_ok() as usize;
            if let Err(error) = result {
                assert!(!format!("{error} {error:?}").contains("hunter2"), "number {number}: {error}");
            }
        }
        assert!((50..2000).contains(&fine), "{fine}");
    }).await;
}
