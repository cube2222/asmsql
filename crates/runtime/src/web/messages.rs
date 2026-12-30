//! HTTP/1.1, as far as reading and writing files needs it: one request at a time per connection.
//!
//! The body of a response can be read right into the buffers where it's needed in the end.

use http::{
    Method, Request, Response,
    header::{CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING},
};
use std::{
    io,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

pub trait Stream: AsyncRead + AsyncWrite + Send + Sync + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin> Stream for T {}

pub struct Connection {
    stream: Box<dyn Stream>,
    /// What was received but not read yet: `received[start..end]`.
    received: Vec<u8>,
    start: usize,
    end: usize,
    /// Whether the server allows another request after the current one.
    pub reusable: bool,
    /// How long to wait for a response.
    patience: Duration,
    /// How long to wait for the next bytes. A new request sets it back to `patience`.
    pub longest_pause: Duration,
    /// How long it took until the next bytes came, at most, since the start of the response.
    pub paused: Duration,
}

/// How to tell where the body of a response ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Known(usize),
    Chunked,
    UntilClosed,
}

/// Up to this size, a body is copied to the end of the head.
const SMALL_BODY: usize = 16 << 10;

/// How long a head can be, or what comes after the last piece of a body. Servers usually don't take more than a few KB from others, and send much less.
const LONGEST_HEAD: usize = 1 << 20;

/// How many times longer to wait if a request has a larger one. That's a minute by default.
const PATIENCE_FOR_BODIES: u32 = 12;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Connection {
    pub fn new(stream: impl Stream + 'static, patience: Duration) -> Self {
        Connection { stream: Box::new(stream), received: vec![0; 16 << 10], start: 0, end: 0, reusable: true, patience, longest_pause: patience, paused: Duration::ZERO }
    }

    /// Sends a request and waits for the head of its response. The previous body must have been read.
    pub async fn send(&mut self, request: &Request<impl AsRef<[u8]>>) -> io::Result<Response<Length>> {
        let body = request.body().as_ref();
        let (started, mut head) = (Instant::now(), encode(request));
        self.longest_pause = self.patience;
        // So that small ones are a single packet.
        let rest = if body.len() <= SMALL_BODY {
            head.extend_from_slice(body);
            &[]
        } else {
            self.longest_pause = self.patience * PATIENCE_FOR_BODIES;
            body
        };
        for bytes in [&head[..], rest] {
            if let Err(error) = self.write(bytes, started).await {
                // Servers that refuse a request may not wait for all of it.
                let response = self.head().await.map_err(|_| error);
                self.reusable = false;
                return response;
            }
        }
        self.longest_pause = self.longest_pause.max(started.elapsed());
        self.head().await
    }

    /// The operating system takes some megabytes at once, and then nothing until most of that has arrived. Over a slow network, that takes long, but not longer than everything
    /// before it.
    async fn write(&mut self, mut bytes: &[u8], started: Instant) -> io::Result<()> {
        let hangs = |_| io::Error::new(io::ErrorKind::TimedOut, "the server doesn't take more bytes");
        while !bytes.is_empty() {
            let longest_pause = self.longest_pause.max(started.elapsed());
            let n = timeout(longest_pause, self.stream.write(bytes)).await.map_err(hangs)??;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        timeout(self.longest_pause.max(started.elapsed()), self.stream.flush()).await.map_err(hangs)?
    }

    /// Waits for the head of a response.
    async fn head(&mut self) -> io::Result<Response<Length>> {
        let mut before = 0;
        loop {
            if let Some((response, len)) = parse_head(&self.received[self.start..self.end])? {
                self.start += len;
                if response.status().is_informational() {
                    // The real one comes later.
                    before += len;
                    check_head(before)?;
                    continue;
                }
                self.paused = Duration::ZERO;
                self.reusable = response.headers().get(CONNECTION).is_none_or(|value| !value.as_bytes().eq_ignore_ascii_case(b"close"));
                return Ok(response);
            }
            check_head(before + self.end - self.start)?;
            self.receive().await?;
        }
    }

    /// Waits for more bytes, after those that weren't read yet.
    async fn receive(&mut self) -> io::Result<()> {
        self.received.copy_within(self.start..self.end, 0);
        (self.start, self.end) = (0, self.end - self.start);
        if self.end == self.received.len() {
            self.received.resize(2 * self.end, 0);
        }
        let (started, target) = (Instant::now(), &mut self.received[self.end..]);
        self.end += read(&mut self.stream, target, self.longest_pause).await?;
        self.paused = self.paused.max(started.elapsed());
        Ok(())
    }

    /// Reads some bytes of a body, but at least one. The target must not be longer than what's left of
    /// the body.
    pub async fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        let n = target.len().min(self.end - self.start);
        if n > 0 {
            target[..n].copy_from_slice(&self.received[self.start..self.start + n]);
            self.start += n;
            return Ok(n);
        }
        let started = Instant::now();
        let n = read(&mut self.stream, target, self.longest_pause).await?;
        self.paused = self.paused.max(started.elapsed());
        Ok(n)
    }

    async fn read_exact(&mut self, mut target: &mut [u8]) -> io::Result<()> {
        while !target.is_empty() {
            let n = self.read(target).await?;
            target = &mut target[n..];
        }
        Ok(())
    }

    /// Reads a whole body. If it's larger than this, that's an [error](io::ErrorKind::FileTooLarge), also if the server only says so.
    pub async fn body(&mut self, length: Length, most: usize) -> io::Result<Vec<u8>> {
        let mut body = vec![];
        let check = |len: usize| if len <= most { Ok(()) } else { Err(io::Error::from(io::ErrorKind::FileTooLarge)) };
        match length {
            Length::Known(len) => {
                check(len)?;
                // With room for some padding, so that adding it doesn't need another copy.
                body.reserve_exact(len + 64);
                body.resize(len, 0);
                self.read_exact(&mut body).await?;
            }
            Length::Chunked => loop {
                let line = self.line().await?;
                let len = line.split(';').next().and_then(|len| usize::from_str_radix(len.trim(), 16).ok());
                let (len, start) = (len.ok_or_else(|| invalid("invalid length of a chunk"))?, body.len());
                if len == 0 {
                    // There can be more headers.
                    let mut after = 0;
                    loop {
                        match self.line().await?.len() {
                            0 => return Ok(body),
                            len => after += len,
                        }
                        check_head(after)?;
                    }
                }
                check(start.saturating_add(len))?;
                body.resize(start + len, 0);
                self.read_exact(&mut body[start..]).await?;
                self.line().await?;
            },
            Length::UntilClosed => {
                self.reusable = false;
                let mut some = vec![0; 64 << 10];
                loop {
                    match self.read(&mut some).await {
                        Ok(len) => body.extend(&some[..len]),
                        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                        Err(error) => return Err(error),
                    }
                    check(body.len())?;
                }
            }
        }
        Ok(body)
    }

    /// Reads up to the end of a line, and returns the line without it.
    async fn line(&mut self) -> io::Result<String> {
        loop {
            let received = &self.received[self.start..self.end];
            if let Some(len) = received.windows(2).position(|end| end == b"\r\n") {
                let line = String::from_utf8_lossy(&received[..len]).into_owned();
                self.start += len + 2;
                return Ok(line);
            }
            check_head(received.len())?;
            self.receive().await?;
        }
    }
}

fn check_head(len: usize) -> io::Result<()> {
    if len <= LONGEST_HEAD { Ok(()) } else { Err(invalid("the head of the answer never ends")) }
}

/// Reads at least one byte.
async fn read(stream: &mut (impl AsyncRead + Unpin), target: &mut [u8], longest_pause: Duration) -> io::Result<usize> {
    match timeout(longest_pause, stream.read(target)).await {
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "the server doesn't answer")),
        Ok(Ok(0)) => Err(io::ErrorKind::UnexpectedEof.into()),
        Ok(n) => n,
    }
}

/// Everything that comes before the body.
fn encode(request: &Request<impl AsRef<[u8]>>) -> Vec<u8> {
    let (uri, body) = (request.uri(), request.body().as_ref());
    let target = uri.path_and_query().map_or("/", |target| target.as_str());
    let mut head = format!("{} {target} HTTP/1.1\r\n", request.method()).into_bytes();
    let mut header = |name: &str, value: &[u8]| head.extend([name.as_bytes(), b": ", value, b"\r\n"].concat());
    if !request.headers().contains_key(HOST) {
        header("host", uri.authority().map_or("", |host| host.as_str()).as_bytes());
    }
    // Without it, some servers don't take a request that could have a body.
    if (!body.is_empty() || matches!(*request.method(), Method::PUT | Method::POST)) && !request.headers().contains_key(CONTENT_LENGTH) {
        header("content-length", body.len().to_string().as_bytes());
    }
    request.headers().iter().for_each(|(name, value)| header(name.as_str(), value.as_bytes()));
    head.extend(b"\r\n");
    head
}

/// Returns `None` if it isn't complete yet, and otherwise also its length in bytes.
fn parse_head(bytes: &[u8]) -> io::Result<Option<(Response<Length>, usize)>> {
    let mut headers = [httparse::EMPTY_HEADER; 256];
    let mut head = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(len) = head.parse(bytes).map_err(|_| invalid("invalid HTTP response"))? else {
        return Ok(None);
    };
    let mut response = Response::builder().status(head.code.expect("the head is complete"));
    for header in head.headers {
        response = response.header(header.name, header.value);
    }
    let mut response = response.body(Length::UntilClosed).map_err(|_| invalid("invalid HTTP headers"))?;
    let header = |name| response.headers().get(name).and_then(|value| value.to_str().ok());
    *response.body_mut() = if header(TRANSFER_ENCODING).is_some_and(|encoding| encoding.eq_ignore_ascii_case("chunked")) {
        Length::Chunked
    } else if response.status() == http::StatusCode::NO_CONTENT {
        Length::Known(0)
    } else {
        header(CONTENT_LENGTH).and_then(|len| len.parse().ok()).map_or(Length::UntilClosed, Length::Known)
    };
    Ok(Some((response, len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers a request with the given bytes, a few at a time.
    fn answer(response: &'static [u8], step: usize) -> io::Result<(Response<Length>, Vec<u8>, bool)> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let (client, mut server) = tokio::io::duplex(step);
            let server = async move {
                let mut request = vec![0; 38];
                server.read_exact(&mut request).await.unwrap();
                assert_eq!(request, b"GET /a?b=c HTTP/1.1\r\nhost: host:80\r\n\r\n"[..38]);
                // The client may be gone already.
                let _ = server.write_all(response).await;
            };
            let client = async {
                let mut connection = Connection::new(client, Duration::from_millis(50));
                let response = connection.send(&Request::get("http://host:80/a?b=c").body([0; 0]).unwrap()).await?;
                let body = connection.body(*response.body(), 1000).await?;
                Ok((response, body, connection.reusable))
            };
            tokio::join!(server, client).1
        })
    }

    #[test]
    fn kinds_of_bodies() {
        for step in [1, 7, 1000] {
            let (response, body, reusable) = answer(b"HTTP/1.1 206 Partial\r\nContent-Length: 5\r\nETag: \"x\"\r\n\r\nhello", step).unwrap();
            assert_eq!((response.status().as_u16(), &body[..], reusable), (206, &b"hello"[..], true));
            assert_eq!(response.headers()["etag"], "\"x\"");
            let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nhell\r\nb;x=y\r\no, how are \r\n0\r\na: b\r\n\r\n";
            let (_, body, reusable) = answer(chunked, step).unwrap();
            assert_eq!((&body[..], reusable), (&b"hello, how are "[..], false));
            let (_, body, reusable) = answer(b"HTTP/1.1 200 OK\r\n\r\nhello", step).unwrap();
            assert_eq!((&body[..], reusable), (&b"hello"[..], false));
        }
    }

    #[test]
    fn answers_before_the_real_one() {
        for step in [1, 1000] {
            let (response, body, _) = answer(b"HTTP/1.1 103 Early Hints\r\nLink: </x>\r\n\r\nHTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi", step).unwrap();
            assert_eq!((response.status().as_u16(), &body[..]), (200, &b"hi"[..]));
        }
    }

    /// Whatever a server sends again and again, it's an error at some point, and never takes much memory.
    #[test]
    fn endless_answers() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        for (start, again, kind) in [
            ("HTTP/1.1 200 OK\r\n".to_string(), "X-Y: z\r\n", io::ErrorKind::InvalidData),
            ("HTTP/1.1 200 OK\r\nX: ".into(), "yyyyyyyyyyyyyyyyyyyyyyyyyyyyyy", io::ErrorKind::InvalidData),
            ("".into(), "HTTP/1.1 103 Early Hints\r\n\r\n", io::ErrorKind::InvalidData),
            // The length of a chunk, what comes after the last one, and chunks.
            (head.into(), "0000000000000000000000000000000000", io::ErrorKind::InvalidData),
            (format!("{head}0\r\n"), "X-Y: z\r\n", io::ErrorKind::InvalidData),
            (head.into(), "2\r\nhi\r\n", io::ErrorKind::FileTooLarge),
            (format!("{head}FFFFFFFFFFFFFFFF\r\n"), "hi", io::ErrorKind::FileTooLarge),
            // It only has to say that.
            ("HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n".into(), "hi", io::ErrorKind::FileTooLarge),
            ("HTTP/1.1 200 OK\r\n\r\n".into(), "hi", io::ErrorKind::FileTooLarge),
        ] {
            let (connection, error) = runtime.block_on(async {
                let (client, mut server) = tokio::io::duplex(64 << 10);
                let bytes = [start.as_bytes(), &again.as_bytes().repeat(1000)[..]];
                let send = async {
                    server.write_all(bytes[0]).await?;
                    loop {
                        server.write_all(bytes[1]).await?;
                    }
                };
                let mut connection = Connection::new(client, Duration::from_secs(5));
                let receive = async {
                    let response = connection.send(&Request::get("http://host/").body([0; 0]).unwrap()).await?;
                    connection.body(*response.body(), 100_000).await
                };
                let error = tokio::select! {
                    received = receive => received.unwrap_err(),
                    sent = send => { let _: io::Result<()> = sent; panic!("nobody reads it") }
                };
                (connection, error)
            });
            assert_eq!(error.kind(), kind, "{start}{again}: {error}");
            assert!(connection.received.len() <= 4 * LONGEST_HEAD);
        }
    }

    /// Sends a body to a server that reads so many bytes of the request, answers, and closes the connection. After every 1,000 bytes, it pauses for so many milliseconds.
    fn send(len: usize, reads: usize, pause: u64) -> io::Result<(u16, Vec<u8>)> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let (client, mut server) = tokio::io::duplex(1000);
            let server = async move {
                let mut request = vec![0; reads];
                for bytes in request.chunks_mut(1000) {
                    server.read_exact(bytes).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(pause)).await;
                }
                server.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await.unwrap();
                request
            };
            let client = async {
                let mut connection = Connection::new(client, Duration::from_millis(50));
                let response = connection.send(&Request::put("http://host/a").body(vec![b'x'; len]).unwrap()).await?;
                Ok::<_, io::Error>(response.status().as_u16())
            };
            let (request, response) = tokio::join!(server, client);
            Ok((response?, request))
        })
    }

    #[test]
    fn bodies_of_requests() {
        for len in [0, 5, SMALL_BODY, SMALL_BODY + 1, 100_000] {
            let head = format!("PUT /a HTTP/1.1\r\nhost: host\r\ncontent-length: {len}\r\n\r\n");
            let (status, request) = send(len, head.len() + len, 0).unwrap();
            assert_eq!(status, 403);
            assert!(request.starts_with(head.as_bytes()) && request[head.len()..].iter().all(|byte| *byte == b'x'));
        }
        // It says no before it has read everything.
        assert_eq!(send(100_000, 500, 0).unwrap().0, 403);
        // Slow, but it never stops for 600 ms.
        assert_eq!(send(40_000, 40_000, 20).unwrap().0, 403);
    }

    #[test]
    fn hanging() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let (client, _server) = tokio::io::duplex(1000);
            let mut connection = Connection::new(client, Duration::from_millis(5));
            let error = connection.send(&Request::get("http://host/").body([0; 0]).unwrap()).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        });
    }

    #[test]
    fn broken_responses() {
        for (response, kind) in [
            (&b""[..], io::ErrorKind::UnexpectedEof),
            (b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nhello", io::ErrorKind::UnexpectedEof),
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n", io::ErrorKind::UnexpectedEof),
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nx\r\n", io::ErrorKind::InvalidData),
            (b"nonsense\r\n\r\n", io::ErrorKind::InvalidData),
        ] {
            assert_eq!(answer(response, 1000).unwrap_err().kind(), kind);
        }
    }
}
