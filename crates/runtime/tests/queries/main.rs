//! Runs whole queries, and compares the results with DuckDB's.

mod arrays;
mod as_of;
mod best_rows;
mod blobs;
mod by_hand;
mod calculated_like;
mod calculated_regex;
// The other test program needs more of it.
#[allow(dead_code)]
mod changes;
mod cold_files;
mod common;
mod compressed;
mod constants;
mod conveniences;
mod copy;
mod counts;
mod copy_compressed;
mod copy_parquet;
mod copy_partitions;
mod copy_s3;
mod csv;
mod dates;
mod decimal_bits;
mod every_query;
mod expressions;
mod file_names;
mod file_options;
mod first_groups;
mod folders;
mod functions;
mod grouped_by_code;
mod grouped_first;
mod grouping_sets;
#[path = "../broken/handmade.rs"]
#[allow(dead_code)]
mod handmade;
mod integers;
mod infinite_dates;
mod intervals;
mod join_order;
mod joins;
mod json;
mod json_arrays;
mod json_files;
mod json_values;
mod large;
mod large_decimals;
mod lines;
mod list_items;
mod lists;
mod maps;
mod memory;
mod more_texts;
mod needed_rows;
mod needed_values;
mod names_in_with;
mod nested;
mod numbers;
mod once;
mod orders;
mod other_names;
mod other_types;
mod pairs;
mod parquet;
mod parquet_writer;
mod parts;
mod patterns;
mod periods;
mod pivots;
mod quantiles;
mod random_columns;
mod random_files;
mod random_lists;
mod random_numbers;
mod random_structs;
mod real_files;
mod rare_functions;
mod reader_memory;
mod record;
mod recursion;
mod s3;
mod s3_server;
mod scripts;
mod series;
mod sessions;
mod sets;
mod sketches;
mod slow_storage;
mod spilling;
mod stored;
mod string_agg;
mod structs;
mod subqueries;
mod summaries;
mod syntax;
mod text;
mod tpcds;
mod typical;
mod union_by_name;
mod uuids;
mod web;
mod web_server;
mod windows;
mod without_formats;
mod words;
mod zones;

use std::alloc::{GlobalAlloc, Layout, System};

/// Overwrites memory that's freed. If a result still has the address of something in there, it's wrong right away, and not only once somebody else uses the memory.
struct Overwriting;

/// Larger memory goes back to the system, where nobody can read it anymore. All that's smaller is overwritten.
const MOST: usize = 256 << 10;

/// On Linux, that has to be said. Otherwise, the C library keeps more and more of what's freed, and for each thread on its own. A test with many engines then takes
/// several GB for a small table.
///
/// Both numbers are a trade-off: with 64 KB and memory for two threads, all tests together took twice as long, because threads waited for each other. With 1 MB and memory
/// for each thread, `sets::` needed more than 7 GB. Nothing in here may ask for memory, or it waits forever.
fn give_large_memory_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            for (setting, value) in [(libc::M_MMAP_THRESHOLD, MOST as i32), (libc::M_ARENA_MAX, 4)] {
                assert_eq!(unsafe { libc::mallopt(setting, value) }, 1);
            }
        });
    }
}

unsafe impl GlobalAlloc for Overwriting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        give_large_memory_back();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        give_large_memory_back();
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
