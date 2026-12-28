//! Runs whole queries, and compares the results with DuckDB's.

mod best_rows;
mod by_hand;
mod calculated_like;
mod calculated_regex;
// The other test program needs more of it.
#[allow(dead_code)]
mod changes;
mod common;
mod csv;
mod expressions;
mod functions;
mod grouping_sets;
#[path = "../broken/handmade.rs"]
#[allow(dead_code)]
mod handmade;
mod join_order;
mod joins;
mod json;
mod json_values;
mod large;
mod lines;
mod lists;
mod memory;
mod needed_rows;
mod needed_values;
mod once;
mod orders;
mod parquet;
mod parquet_writer;
mod random_columns;
mod random_files;
mod random_lists;
mod random_snappy;
mod random_zstd;
mod real_files;
mod reader_memory;
mod record;
mod recursion;
mod s3;
mod s3_server;
mod sets;
mod slow_storage;
mod stored;
mod string_agg;
mod subqueries;
mod text;
mod tpcds;
mod windows;

use std::alloc::{GlobalAlloc, Layout, System};

/// Overwrites memory that's freed. If a result still has the address of something in there, it's wrong right away, and not only once somebody else uses the memory.
struct Overwriting;

/// Larger memory usually goes back to the system, where nobody can read it anymore.
const MOST: usize = 64 << 10;

unsafe impl GlobalAlloc for Overwriting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        unsafe {
            memory.write_bytes(b'?', layout.size().min(MOST));
            System.dealloc(memory, layout);
        }
    }

    unsafe fn realloc(&self, memory: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if layout.size() > MOST {
            return unsafe { System.realloc(memory, layout, size) };
        }
        unsafe {
            let new = self.alloc(Layout::from_size_align_unchecked(size, layout.align()));
            if !new.is_null() {
                new.copy_from_nonoverlapping(memory, size.min(layout.size()));
                self.dealloc(memory, layout);
            }
            new
        }
    }
}

#[global_allocator]
static ALLOCATOR: Overwriting = Overwriting;
