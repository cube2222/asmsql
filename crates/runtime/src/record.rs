//! What a query decided and learned while it ran, for whoever wants to see that. Without anyone, nothing of it costs anything.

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
