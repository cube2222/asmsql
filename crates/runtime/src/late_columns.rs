//! Whether it's worth it to read some columns only for the rows that a `LIMIT` leaves, see [`Later`].

use compiler::Later;
use extension::{Piece, Table};
use std::{collections::BTreeSet, fmt, sync::Arc};

/// A table made of files.
pub struct LateColumns {
    pub table: Arc<dyn Table>,
    pub is_remote: bool,
    /// See [`Options::late_from`](crate::Options::late_from).
    pub from: u64,
}

/// For each row that's needed, about so many others are read as well, because pages are read as a whole. Somewhere else, that's a whole piece.
const ROWS_OF_PAGE: usize = 16 << 10;

/// Large tables have more pieces than it's worth looking at.
const MOST_PIECES: usize = 1000;

impl Later for LateColumns {
    fn is_worth_it(&self, columns: &BTreeSet<usize>, rows: usize) -> bool {
        let Some(pieces) = self.table.pieces().filter(|_| !columns.is_empty()) else { return false };
        let all = pieces.pieces();
        let looked_at = all.len().min(MOST_PIECES);
        let bytes: u64 = (0..looked_at).map(|piece| pieces.bytes(piece, columns)).sum();
        let of_piece = all[..looked_at].iter().map(|Piece { rows, .. }| rows).sum::<usize>() as f64 / looked_at.max(1) as f64;
        let of_page = if self.is_remote { of_piece } else { of_piece.min(ROWS_OF_PAGE as f64) };
        let needed = (rows as f64 * of_page / (of_piece * all.len() as f64)).min(1.0);
        let saved = bytes as f64 * all.len() as f64 / looked_at.max(1) as f64 * (1.0 - needed);
        saved >= self.from as f64
    }
}

impl fmt::Debug for LateColumns {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "columns that can be read later")
    }
}
