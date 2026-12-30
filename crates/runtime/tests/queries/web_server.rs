//! A local server for files, like the ones on the web. Each of them does something else if it's asked for a part of a file, and the first folder of a URL says which one it is.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};

/// Every folder that works.
pub const WAYS: [&str; 13] = [
    // As it should be, with a tag, a date, or neither of them.
    "good", "date", "nothing",
    // It sends everything if it's asked for the last bytes, or says that there's no such part.
    "from-start", "strict",
    // It always sends everything: with its size, in pieces, or without saying how much that is.
    "whole", "pieces", "until-closed",
    // Parts come in pieces, without saying how much that is.
    "parts-in-pieces",
    // The file is somewhere else, and there it only works a few times.
    "moved", "expires",
    // It can't answer every other time, or stops in the middle.
    "busy", "breaks",
];

pub struct WebServer {
    pub url: String,
    files: Arc<BTreeMap<String, Vec<u8>>>,
    /// The path and the range of each request.
    pub requests: Arc<Mutex<Vec<(String, Option<String>)>>>,
}

struct Reply<'a> {
    status: &'a str,
    headers: Vec<String>,
    body: &'a [u8],
    in_pieces: bool,
    has_length: bool,
    /// Closes the connection after half of the body.
    breaks: bool,
}

impl WebServer {
    pub fn start(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> WebServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (files, requests) = (Arc::new(files.into_iter().collect::<BTreeMap<_, _>>()), Arc::<Mutex<Vec<_>>>::default());
        let server = WebServer { url: format!("http://{}", listener.local_addr().unwrap()), files: files.clone(), requests: requests.clone() };
        // It ends with the process.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (files, requests) = (files.clone(), requests.clone());
                std::thread::spawn(move || _ = connection(stream.unwrap(), &files, &requests));
            }
        });
        server
    }

    pub fn size(&self, file: &str) -> usize {
        self.files[file].len()
    }

    /// The ranges that were asked for since the last call.
    pub fn take_requests(&self) -> Vec<(String, Option<String>)> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

fn connection(stream: TcpStream, files: &BTreeMap<String, Vec<u8>>, requests: &Mutex<Vec<(String, Option<String>)>>) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let (mut lines, mut stream) = (BufReader::new(stream.try_clone()?).lines(), stream);
    while let Some(start) = lines.next() {
        let start = start?;
        let path = start.split(' ').nth(1).unwrap_or_default().to_string();
        let mut range = None;
        for line in lines.by_ref() {
            let line = line?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(": ").unwrap();
            assert!(name != "authorization");
            if name == "range" {
                range = Some(value.to_string());
            }
        }
        let number = {
            let mut requests = requests.lock().unwrap();
            requests.push((path.clone(), range.clone()));
            requests.iter().filter(|(other, _)| *other == path).count()
        };
        let reply = answer(&path, range.as_deref(), number, files);
        let mut head = format!("HTTP/1.1 {}\r\n{}", reply.status, reply.headers.iter().map(|header| format!("{header}\r\n")).collect::<String>());
        if reply.in_pieces {
            head += "Transfer-Encoding: chunked\r\n";
        } else if reply.has_length {
            head += &format!("Content-Length: {}\r\n", reply.body.len());
        }
        stream.write_all(format!("{head}\r\n").as_bytes())?;
        if reply.breaks {
            stream.write_all(&reply.body[..reply.body.len() / 2])?;
            return Ok(());
        }
        if reply.in_pieces {
            for piece in reply.body.chunks(5000) {
                stream.write_all(format!("{:x}\r\n", piece.len()).as_bytes())?;
                stream.write_all(piece)?;
                stream.write_all(b"\r\n")?;
            }
            stream.write_all(b"0\r\n\r\n")?;
        } else {
            stream.write_all(reply.body)?;
            if !reply.has_length {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// `number` says how often it was asked for this path.
fn answer<'a>(path: &str, range: Option<&str>, number: usize, files: &'a BTreeMap<String, Vec<u8>>) -> Reply<'a> {
    let error = |status| Reply { status, headers: vec![], body: b"sorry", in_pieces: false, has_length: true, breaks: false };
    let moved = |to: String| Reply { headers: vec![format!("Location: {to}")], ..error("302 Found") };
    let (way, name) = path[1..].split_once('/').unwrap_or_default();
    let Some(file) = files.get(&name.split('?').next().unwrap().replace("%20", " ")) else { return error("404 Not Found") };
    match way {
        "moved" => return moved(format!("/good/{name}")),
        // Each of these places only works three times.
        "expires" => return moved(format!("../place-{number}/{name}")),
        "loop" => return moved(path.into()),
        "secret" => return error("403 Forbidden"),
        "huge" => return Reply { headers: vec![format!("Content-Range: bytes 0-4/{}", u64::MAX)], ..error("206 Partial Content") },
        "confused" => return error("416 Range Not Satisfiable"),
        "busy" if number % 2 == 1 => return error("503 Service Unavailable"),
        "hangs" if number == 2 => std::thread::sleep(Duration::from_secs(1)),
        _ if way.starts_with("place-") && number > 3 => return error("403 Forbidden"),
        _ => {}
    }
    let size = file.len();
    let part = range.map(|range| {
        let (start, end) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
        match (start.parse::<usize>(), end.parse::<usize>()) {
            (Err(_), Ok(len)) => (true, size.saturating_sub(len)..size),
            (Ok(start), Ok(end)) => (false, start..size.min(end + 1)),
            _ => panic!("{range}"),
        }
    });
    let mut headers = match way {
        "date" => vec!["Last-Modified: Tue, 29 Dec 2026 10:00:00 GMT".to_string()],
        "nothing" => vec![],
        "replaced" => vec![format!("ETag: \"{number}\"")],
        _ => vec!["ETag: \"abc\"".into(), "Last-Modified: Tue, 29 Dec 2026 10:00:00 GMT".into()],
    };
    let sends_all = ["whole", "pieces", "until-closed"].contains(&way);
    if !sends_all {
        headers.push("Accept-Ranges: bytes".into());
    }
    let (status, body) = match part {
        Some((true, _)) if way == "strict" => {
            headers.push(format!("Content-Range: bytes */{size}"));
            return Reply { headers, ..error("416 Range Not Satisfiable") };
        }
        Some((is_last, part)) if !sends_all && !(is_last && way == "from-start") => {
            if part.is_empty() {
                headers.push(format!("Content-Range: bytes */{size}"));
                return Reply { headers, ..error("416 Range Not Satisfiable") };
            }
            headers.push(format!("Content-Range: bytes {}-{}/{size}", part.start, part.end - 1));
            ("206 Partial Content", &file[part])
        }
        _ => ("200 OK", &file[..]),
    };
    Reply { status, headers, body, in_pieces: ["pieces", "parts-in-pieces"].contains(&way), has_length: way != "until-closed", breaks: way == "breaks" && number % 3 != 0 }
}
