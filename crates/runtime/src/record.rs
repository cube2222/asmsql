//! What a query decided and learned while it ran, for whoever wants to see that. Without anyone, nothing of it costs anything.

use extension::grouped;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Something that was decided, or turned out, at some time after the query started.
#[derive(Clone, Debug)]
pub struct Note {
    pub at: Duration,
    pub text: String,
}

/// A time in milliseconds, such as `1,046.23 ms`.
pub fn in_ms(time: Duration) -> String {
    let hundredths = (time.as_secs_f64() * 100_000.0).round() as usize;
    format!("{}.{:02} ms", grouped(hundredths / 100), hundredths % 100)
}

pub struct Record {
    start: Instant,
    notes: Mutex<Vec<Note>>,
}

impl Record {
    pub fn new() -> Self {
        Record { start: Instant::now(), notes: Mutex::default() }
    }

    pub fn note(&self, text: String) {
        let at = self.start.elapsed();
        self.notes.lock().unwrap().push(Note { at, text });
    }

    pub fn take(&self) -> Vec<Note> {
        std::mem::take(&mut self.notes.lock().unwrap())
    }
}
