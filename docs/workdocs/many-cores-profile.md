# Where the CPU time goes with 16 and with 32 cores

For 86e0cd31 on the m9g.8xlarge, on 2026-12-29. The first part is from `PERF=1 scripts/scaling.py`. The second has the slowest generated kernels with 32 cores as instructions, with their share of the time in that kernel. The processor usually puts the time for a slow instruction on the next one, or a few later. Delete this file once it's not needed anymore.

## By function

```

=== tpcds 76
cores     clock      user    system  cores in use
    1    3497.5    3366.0     131.0    1.0
    2    1805.8    3400.3     125.0    2.0
    4     940.1    3396.4     138.0    3.8
    8     515.5    3433.9     136.4    6.9
   16     310.8    3582.9     155.9   12.0
   32     547.9   14528.2     191.9   26.9

CPU time in ms, by how much it grows
 16 cores  32 cores
   3738.7   14720.1  everything
     52.3   10630.6  __aarch64_cas4_acq
                       hottest: +1c 6738, +18 3707, +2c 90, +0 31, +8 24, +28 18
                       10631 from <std::sys::sync::rwlock::futex::RwLock>::read_contended < runtime::kernels::sorter < <runtime::text::Texts>::keep_all < <runtime::rows::Writer>::keep_texts < <runtime::rows::Writer>::add
                       0 from <std::sys::sync::condvar::futex::Condvar>::wait < <tokio::runtime::scheduler::multi_thread::park::Inner>::park_condvar < <tokio::runtime::scheduler::multi_thread::worker::Context>::park_internal < <tokio::runtime::scheduler::multi_thread::worker::Context>::run < <tokio::runtime::context::scoped::Scoped>::set
                       0 from <std::sys::sync::once::futex::Once>::call < <std::sync::once_lock::OnceLock>::initialize::<<std::sync::once_lock::OnceLock>::get_or_init<<runtime::batch:: < <runtime::batch::TextKernels>::calculate < <runtime::memory::MemoryBatch as runtime::batch::Columns>::all < <runtime::batch::Batch>::load
     60.4     798.7  runtime::kernels::sorter
                       hottest: +60 364, +264 293, +44 116, +9c 15, +530 2, +49c 2
                       799 from <runtime::text::Texts>::keep_all < <runtime::rows::Writer>::keep_texts < <runtime::rows::Writer>::add < <runtime::rows::Worker as runtime::sink::Sink>::batch < <runtime::joins::copies::Worker>::pass_on
      1.2     235.0  generated, 1 pages, in <runtime::parquet::content::Content>::next_piece
      0.0     220.2  generated, 4 pages, in <runtime::parquet::content::Content>::next_piece
      0.9      95.6  <std::sys::sync::rwlock::futex::RwLock>::read_contended
     51.8     106.3  generated, 1 pages, in <runtime::parquet::RowGroupBatch>::read_trusted
    123.2     170.2  <runtime::memory::Chunk>::add
      0.0      27.1  generated, 4 pages, in <runtime::parquet::content::Content>::skip_far
      1.2      26.3  generated, 1 pages, in <runtime::parquet::content::Content>::skip_far
      0.0      16.7  generated, 4 pages, in <runtime::parquet::content::Content>::copy_to
      0.0      12.0  generated, 4 pages, in <runtime::parquet::content::Content>::with_room
     10.8      21.2  generated, 2 pages, in <runtime::batch::Batch>::run_kernel::<<runtime::batch::Batch>::filter::{closure#0}>::{closure#0}
      0.0       9.8  generated, 8 pages, in <runtime::batch::Batch>::run_kernel::<<runtime::batch::Batch>::filter::{closure#0}>::{closure#0}
      0.0       7.2  generated, 4 pages, in <runtime::batch::Picked>::pick
     43.3      50.2  generated, 1 pages, in <runtime::parquet::content::Content>::copy_to
      0.0       6.8  generated, 1 pages, in <runtime::joins::lookup::Lookup>::run
      0.0       6.8  generated, 1 pages, in <runtime::batch::Batch>::run_kernel::<<runtime::rows::Worker as runtime::sink::Sink>::batch::{closure#0}::{clo
      0.0       6.3  generated, 3 pages, in <runtime::groups::Worker as runtime::sink::Sink>::batch
      5.2      11.2  generated, 7 pages, in <runtime::batch::Picked>::pick
     10.9      15.4  generated, 1 pages, in <runtime::groups::Worker as runtime::sink::Sink>::batch
      8.5      12.4  system: contpte_get_and_clear_full_ptes
      1.2       4.9  generated, 1 pages, in <runtime::joins::lookup::KeyKernel>::run
     99.5     102.8  <runtime::parquet::runs::Levels>::read
      0.0       3.2  generated, 4 pages, in <runtime::parquet::RowGroupBatch>::read_trusted
      1.2       4.4  generated, 1 pages, in runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim

=== tpcds 59
cores     clock      user    system  cores in use
    1    6594.5    6501.6      92.0    1.0
    2    3544.2    6515.0      97.0    1.9
    4    2012.2    6522.2     116.0    3.3
    8    1256.8    6574.2     154.0    5.4
   16     878.4    6637.0     300.5    7.9
   32     721.8    7281.7     827.1   11.2

CPU time in ms, by how much it grows
 16 cores  32 cores
   6937.5    8108.8  everything
    169.8     642.7  system: __pi_clear_page
                       hottest: +34 630, +30 8, +38 3, +3c 1, +0 0
                       640 from get_page_from_freelist < __alloc_frozen_pages_noprof < alloc_pages_mpol < folio_alloc_mpol_noprof < vma_alloc_folio_noprof
                       3 from get_page_from_freelist < __alloc_frozen_pages_noprof < alloc_pages_mpol < alloc_frozen_pages_noprof < alloc_pages_noprof
      6.5     403.8  generated, 1 pages, in <runtime::groups::Merger>::merge
                       hottest: +58 147, +6c 45, +134 44, +a8 36, +8c 30, +ec 9
                       404 from <runtime::groups::Merger>::run < runtime::broken::catch
    330.1     551.2  generated, 1 pages, in <runtime::groups::Collector>::partition
                       hottest: +e8 59, +fc 51, +c4 46, +e4 45, +4c 36, +b8 32
                       551 from <runtime::groups::Collector>::full < <runtime::groups::Worker as runtime::sink::Sink>::batch < <runtime::joins::copies::Worker>::pass_on < <runtime::joins::copies::Worker>::copy < <runtime::joins::copies::Worker as runtime::sink::Sink>::batch
      0.0      73.7  generated, 12 pages, in <runtime::batch::Batch>::start
   2119.7    2179.5  generated, 1 pages, in <runtime::groups::Worker as runtime::sink::Sink>::batch
                       hottest: +22c 476, +258 367, +23c 76, +400 66, +208 26, +248 26
                       2180 from <runtime::joins::copies::Worker>::pass_on < <runtime::joins::copies::Worker>::copy < <runtime::joins::copies::Worker as runtime::sink::Sink>::batch < <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run
    177.2     236.4  generated, 1 pages, in <runtime::parquet::column::Values>::pick
                       hottest: +18 71, +8 69, +3c 13, +40 13, +2c 10, +30 9
                       236 from <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read < <runtime::batch::Batch>::load < <runtime::joins::copies::Worker>::copy::{closure#6}
      0.0      46.7  generated, 2 pages, in <runtime::joins::lookup::Lookup>::run
    268.7     313.1  <runtime::parquet::column::Values>::read
                       hottest: +d08 65, +1284 40, +d48 28, +d90 14, +e70 9, +d2c 9
                       161 from <runtime::parquet::column::ColumnReader>::read < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read < <runtime::parquet::RowGroupBatch as runtime::batch::Columns>::all
                       152 from <runtime::parquet::column::Values>::pick < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read < <runtime::batch::Batch>::load
    700.8     740.5  generated, 1 pages, in <runtime::batch::Picked>::pick
                       hottest: +30 83, +38 76, +40 71, +34 58, +28 57, +24 53
                       588 from <runtime::joins::joined::JoinedBatch>::read < <runtime::batch::Batch>::load < <runtime::groups::Worker as runtime::sink::Sink>::batch < <runtime::joins::copies::Worker>::pass_on < <runtime::joins::copies::Worker>::copy
                       67 from <runtime::batch::Batch>::load < <runtime::joins::copies::Worker>::copy < <runtime::joins::copies::Worker as runtime::sink::Sink>::batch < <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run
                       52 from <runtime::joins::joined::JoinedBatch>::read < <runtime::batch::Batch>::load < <runtime::batch::Batch>::load < <runtime::batch::Batch>::start < <runtime::rows::Worker as runtime::sink::Sink>::batch
     16.2      47.2  system: __rmqueue_pcplist
     51.3      66.7  generated, 1 pages, in <runtime::parquet::content::Content>::copy_to
      2.3      17.2  system: prep_compound_page
    117.5     131.4  [unknown]
     61.6      74.6  <runtime::parquet::runs::Levels>::read
      0.0      11.2  generated, 12 pages, in <runtime::joins::copies::Worker>::copy
    183.2     193.1  generated, 1 pages, in <runtime::joins::lookup::KeyKernel>::run
                       hottest: +170 71, +74 19, +168 16, +16c 14, +174 11, +98 11
                       193 from <runtime::joins::lookup::Lookup>::run < <runtime::batch::Batch>::start < <runtime::joins::copies::Worker as runtime::sink::Sink>::batch < <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run
                       0 from <runtime::joins::estimates::Worker as runtime::sink::Sink>::batch < <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run < runtime::broken::catch::<(), runtime::schedule::run_workers<runtime::Morsel, (runtime::joins::estimates::Worke
     44.9      54.5  <runtime::batch::Picked>::pick
      1.2       6.4  system: page_counter_try_charge
     14.6      19.1  <runtime::parquet::RowGroupBatch>::read_trusted
      2.8       7.1  system: _raw_spin_unlock_irqrestore
      0.0       4.2  generated, 1 pages, in <runtime::groups::Thread>::add
      0.8       3.7  system: mod_memcg_lruvec_state
      0.2       3.0  system: rwsem_spin_on_owner
      9.0      11.2  <runtime::groups::Partitions>::make_room
      3.8       5.8  <runtime::groups::Worker as runtime::sink::Sink>::batch

=== clickbench 18
cores     clock      user    system  cores in use
    1    1181.3    1110.7      61.1    1.0
    2     622.1    1113.1      88.0    1.9
    4     340.7    1171.2      89.0    3.7
    8     211.9    1309.2     137.1    6.8
   16     161.3    1796.4     178.1   12.2
   32     172.0    3558.3     496.3   23.6

CPU time in ms, by how much it grows
 16 cores  32 cores
   1974.6    4054.6  everything
    826.9    1808.3  generated, 1 pages, in <runtime::groups::Worker as runtime::sink::Sink>::batch
                       hottest: +1f8 320, +1d8 232, +210 212, +1c4 124, +1d4 103, +204 102
                       1808 from <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run < runtime::broken::catch::<(), runtime::schedule::run_workers<runtime::Morsel, (runtime::groups::Worker, runtime
    127.9     318.4  system: __pi_clear_page
                       hottest: +34 307, +30 7, +38 4, +0 0, +24 0, +40 0
                       314 from get_page_from_freelist < __alloc_frozen_pages_noprof < alloc_pages_mpol < folio_alloc_mpol_noprof < vma_alloc_folio_noprof
                       4 from get_page_from_freelist < __alloc_frozen_pages_noprof < alloc_pages_mpol < alloc_frozen_pages_noprof < alloc_pages_noprof
     44.8     188.8  generated, 1 pages, in <runtime::groups::Merger>::run
                       hottest: +54 50, +44 46, +1c 38, +5c 21, +40 18, +48 8
                       189 from runtime::broken::catch
    298.3     426.5  generated, 1 pages, in <runtime::parquet::content::Content>::with_room
                       hottest: +80 47, +cc 42, +168 30, +164 25, +174 19, +178 18
                       293 from <runtime::parquet::text::TextReader>::next_page < <runtime::parquet::text::TextReader>::load < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read
                       134 from <runtime::parquet::text::TextReader>::values_of < <runtime::parquet::text::TextReader>::next_page < <runtime::parquet::text::TextReader>::load < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim
                       0 from <runtime::parquet::column::ColumnReader>::values_of < <runtime::parquet::column::ColumnReader>::next_page < <runtime::parquet::column::ColumnReader>::read < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim
    113.4     234.9  generated, 1 pages, in <runtime::parquet::text::TextReader>::load
                       hottest: +2c 100, +30 57, +40 37, +10 8, +18 8, +20 6
                       235 from <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read < <runtime::parquet::RowGroupBatch as runtime::batch::Columns>::all < <runtime::batch::Batch>::load
     43.2     130.9  generated, 1 pages, in <runtime::parquet::column::ColumnReader>::read
                       hottest: +30 18, +8 13, +18 12, +40 11, +38 11, +44 10
                       131 from <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read < <runtime::parquet::RowGroupBatch as runtime::batch::Columns>::all < <runtime::batch::Batch>::load
     66.4     139.0  generated, 1 pages, in <runtime::groups::Collector>::partition
                       hottest: +1c 59, +54 21, +5c 18, +44 16, +40 7, +24 4
                       139 from <runtime::groups::Collector>::full < <runtime::groups::Worker as runtime::sink::Sink>::batch < <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run < runtime::broken::catch::<(), runtime::schedule::run_workers<runtime::Morsel, (runtime::groups::Worker, runtime
     42.3     110.2  [unknown]
                       hottest: +[unknown] 110
                       48 from runtime::snappy::element < runtime::snappy::decompress < <runtime::parquet::content::Content>::with_room < <runtime::parquet::column::ColumnReader>::values_of < <runtime::parquet::column::ColumnReader>::next_page
                       10 from <runtime::text::Texts>::make_room < <runtime::text::Texts>::keep_in < <runtime::text::GroupTexts>::finish < <runtime::groups::Worker as runtime::sink::Sink>::batch < <runtime::parquet::ParquetTable>::run::{closure#7}
                       9 from <runtime::snappy::Pieces as core::iter::traits::iterator::Iterator>::next < <runtime::parquet::content::Content>::next_piece < <runtime::parquet::column::Values>::read < <runtime::parquet::column::ColumnReader>::read < <runtime::parquet::RowGroupBatch>::read_trusted
     29.7      82.7  generated, 1 pages, in <runtime::groups::Merger>::merge
                       hottest: +a8 15, +148 15, +68 14, +104 6, +1dc 3, +b0 3
                       83 from <runtime::groups::Merger>::run < runtime::broken::catch
     50.3      91.9  generated, 1 pages, in <runtime::parquet::text::Loaded>::output
                       hottest: +40 13, +24 13, +3c 11, +34 11, +30 10, +38 8
                       92 from <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read < <runtime::parquet::RowGroupBatch as runtime::batch::Columns>::all < <runtime::batch::Batch>::load
     15.1      51.9  system: __rmqueue_pcplist
      8.7      32.3  <runtime::groups::Partitions>::bytes
    108.2     129.5  generated, 1 pages, in <runtime::batch::TextKernel>::run
                       hottest: +104 18, +108 16, +84 15, +74 11, +88 9, +28 9
                       85 from <runtime::parquet::text::Source>::calculate < <runtime::parquet::text::Loaded>::output < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read
                       44 from <runtime::parquet::text::Source>::entries < <runtime::parquet::text::Source>::calculate < <runtime::parquet::text::Loaded>::output < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim
     46.6      67.2  generated, 1 pages, in <runtime::parquet::content::Content>::copy_to
     17.4      29.0  generated, 1 pages, in <runtime::parquet::text::TextReader>::values_of
      3.8      12.7  generated, 3 pages, in <runtime::groups::Thread>::add
      2.4      10.4  generated, 1 pages, in <runtime::parquet::content::Content>::next_piece
      1.6       9.3  runtime::snappy::choose
      2.2       6.9  system: _raw_spin_unlock_irqrestore
      1.2       5.3  generated, 1 pages, in <runtime::groups::Shared>::grow
      0.4       4.1  <runtime::text::Texts>::make_room
      1.6       5.0  <runtime::batch::Batch>::start
      1.8       4.6  system: get_mem_cgroup_from_objcg
      0.0       2.5  <runtime::groups::Merger>::merge
      1.8       3.4  <runtime::parquet::thrift::Reader>::longer_varint

=== clickbench 5
cores     clock      user    system  cores in use
    1     760.9     724.4      30.0    1.0
    2     390.9     731.0      27.0    1.9
    4     216.5     757.3      33.1    3.7
    8     134.7     852.6      58.2    6.8
   16      92.0     994.3      78.1   11.7
   32      88.2    1658.3     141.1   20.4

CPU time in ms, by how much it grows
 16 cores  32 cores
   1072.4    1799.4  everything
    313.7     616.5  generated, 1 pages, in <runtime::groups::Worker as runtime::sink::Sink>::batch
                       hottest: +140 208, +130 95, +144 87, +134 83, +164 27, +188 13
                       617 from <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run < runtime::broken::catch::<(), runtime::schedule::run_workers<runtime::Morsel, (runtime::groups::Worker, runtime
    197.0     339.3  generated, 1 pages, in <runtime::groups::Merger>::run
                       hottest: +58 105, +24 88, +68 60, +5c 50, +70 5, +60 4
                       339 from runtime::broken::catch
     36.5      90.2  [unknown]
                       hottest: +[unknown] 90
                       52 from runtime::snappy::element < runtime::snappy::decompress < <runtime::parquet::content::Content>::with_room < <runtime::parquet::column::ColumnReader>::values_of < <runtime::parquet::column::ColumnReader>::next_page
                       9 from <runtime::groups::Merger>::merge < <runtime::groups::Merger>::run < runtime::broken::catch < std::sys::backtrace::__rust_begin_short_backtrace < <std::thread::lifecycle::spawn_unchecked::{closure#1} as core::ops::function::FnOnce>::call_once::{shim:vtable
                       7 from <runtime::groups::Merger>::run < runtime::broken::catch < std::sys::backtrace::__rust_begin_short_backtrace < <std::thread::lifecycle::spawn_unchecked::{closure#1} as core::ops::function::FnOnce>::call_once::{shim:vtable < <std::sys::thread::unix::Thread>::new::thread_start
     30.0      82.5  generated, 1 pages, in <runtime::parquet::column::ColumnReader>::read
                       hottest: +8 19, +18 10, +28 7, +30 7, +3c 6, +38 6
                       82 from <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read < <runtime::parquet::RowGroupBatch as runtime::batch::Columns>::all < <runtime::batch::Batch>::load
     51.4      92.4  system: __pi_clear_page
                       hottest: +34 89, +38 3, +30 1, +20 0, +24 0
                       92 from get_page_from_freelist < __alloc_frozen_pages_noprof < alloc_pages_mpol < folio_alloc_mpol_noprof < vma_alloc_folio_noprof
                       0 from get_page_from_freelist < __alloc_frozen_pages_noprof < alloc_pages_mpol < alloc_frozen_pages_noprof < alloc_pages_noprof
     59.9      99.7  generated, 1 pages, in <runtime::groups::Collector>::partition
                       hottest: +68 27, +24 23, +58 20, +5c 13, +2c 7, +70 3
                       100 from <runtime::groups::Collector>::full < <runtime::groups::Worker as runtime::sink::Sink>::batch < <runtime::parquet::ParquetTable>::run::{closure#7} < <runtime::parquet::ParquetTable>::run < runtime::broken::catch::<(), runtime::schedule::run_workers<runtime::Morsel, (runtime::groups::Worker, runtime
    272.0     302.7  generated, 1 pages, in <runtime::groups::Merger>::merge
                       hottest: +94 66, +48 53, +7c 48, +d4 22, +a0 18, +a4 14
                       303 from <runtime::groups::Merger>::run < runtime::broken::catch
                       0 from <runtime::groups::Merger>::run < runtime::broken::catch < runtime::schedule::run_workers < runtime::groups::merge_all < runtime::groups::running::complete_all
     28.6      44.6  generated, 1 pages, in <runtime::parquet::content::Content>::copy_to
                       hottest: +37c 8, +3f0 3, +3b8 3, +1dc 3, +188 2, +1d8 2
                       40 from runtime::parquet::column::read_levels < <runtime::parquet::column::ColumnReader>::next_page < <runtime::parquet::column::ColumnReader>::read < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim
                       4 from <runtime::parquet::column::Values>::read < <runtime::parquet::column::ColumnReader>::read < <runtime::parquet::RowGroupBatch>::read_trusted < runtime::broken::reading::<core::option::Option, <runtime::parquet::RowGroupBatch>::read::{closure#0}, <runtim < <runtime::parquet::RowGroupBatch>::read
      6.3      13.0  system: __rmqueue_pcplist
      0.9       6.6  <runtime::groups::Merger>::merge
      7.1      12.0  <runtime::groups::Partitions>::make_room
      1.6       5.4  generated, 1 pages, in <runtime::groups::Shared>::grow
      2.5       5.6  <runtime::groups::Partitions>::bytes
      0.2       3.2  <runtime::groups::Shared>::partition
      0.0       2.8  <runtime::batch::Batch>::start
      1.2       3.6  system: prep_compound_page
     32.0      33.9  <runtime::parquet::column::Values>::read
      1.5       3.3  runtime::snappy::choose
      0.0       1.7  system: kmem_cache_alloc_noprof
      0.8       2.3  system: filemap_map_folio_range
      0.0       1.3  <runtime::batch::Batch>::load
      0.4       1.4  <runtime::parquet::RowGroupBatch>::read
      3.3       4.2  generated, 1 pages, in <runtime::parquet::content::Content>::next_piece
      0.0       0.8  system: get_page_from_freelist
      0.5       1.2  system: perf_iterate_ctx
```

## The slowest generated kernels

```
=== tpcds 76, 32 cores

--- 9.7% of the CPU time: a kernel of 316 instructions, run by <runtime::parquet::content::Content>::with_room
           68  add	x15, x10, x8
   0.7%    6c  tst	x4, #0x3
           70  csel	x4, x9, x15, ne
   0.9%    74  cmp	x6, #0x11
   0.6%    78  b.cc	0x2bc
   1.8%    7c  ldur	q5, [x4, #1]
   8.7%    80  str	q5, [x7]
   1.1%    84  cmp	x5, #0x10
           88  b.hi	0x2bc
   0.9%    8c  add	x8, x8, x2
           90  add	x7, x7, x5
   1.2%    94  ldr	w2, [x10, x8]
           98  and	x4, x2, #0xff
   1.0%    9c  ldr	x4, [x13, x4, lsl #3]
   2.0%    a0  and	x5, x4, x2, lsr #8
           a4  ubfx	x6, x4, #32, #16
   1.3%    a8  add	x5, x5, x6
           ac  lsr	x4, x4, #56
   1.9%    b0  sub	x6, x7, x5
   0.5%    b4  add	x9, x10, x8
   0.7%    b8  tst	x2, #0x3
   0.7%    bc  csel	x2, x6, x9, ne
   0.9%    c0  cmp	x5, #0x11
           c4  b.cc	0x2bc
   3.4%    c8  ldur	q5, [x2, #1]
  25.2%    cc  str	q5, [x7]
   1.1%    d0  cmp	x4, #0x10
           d4  b.hi	0x2bc
   1.1%    d8  mov	x8, x3
            ...
          14c  csel	x2, x2, x3, cc
          150  str	x2, [x0, #32]
          154  mov	x4, x10
          158  mov	x5, x1
          15c  add	x9, x11, #0x3d
          160  ldp	q5, q6, [x4]
   6.2%   164  ldp	q7, q16, [x4, #32]
   5.4%   168  and	v17.16b, v5.16b, v0.16b
          16c  add	v17.16b, v17.16b, v1.16b
          170  ushr	v18.16b, v5.16b, #2
          174  add	v18.16b, v18.16b, v2.16b

--- 0.9% of the CPU time: a kernel of 48 instructions, run by <runtime::parquet::RowGroupBatch>::read_trusted
            0  ldr	x4, 0xa0
   0.7%     4  ldr	x5, 0xb0
   1.4%     8  ldrb	w6, [x2]
   1.4%     c  ldr	q0, [x0]
   1.4%    10  ubfx	x7, x6, #0, #2
   3.4%    14  ldr	q1, [x4, x7, lsl #4]
   6.6%    18  tbl	v0.16b, {v0.16b}, v1.16b
           1c  ubfx	x7, x6, #0, #2
   0.7%    20  ldrb	w7, [x5, x7]
   0.6%    24  add	x7, x0, x7, lsl #3
   2.7%    28  ldr	q1, [x7]
   5.5%    2c  ubfx	x7, x6, #2, #2
  17.3%    30  ldr	q2, [x4, x7, lsl #4]
   5.5%    34  tbl	v1.16b, {v1.16b}, v2.16b
           38  ubfx	x7, x6, #0, #4
   1.4%    3c  ldrb	w7, [x5, x7]
   2.0%    40  add	x7, x0, x7, lsl #3
   1.3%    44  ldr	q2, [x7]
   1.4%    48  ubfx	x7, x6, #4, #2
  12.8%    4c  ldr	q3, [x4, x7, lsl #4]
   0.7%    50  tbl	v2.16b, {v2.16b}, v3.16b
           54  ubfx	x7, x6, #0, #6
   1.3%    58  ldrb	w7, [x5, x7]
           5c  add	x7, x0, x7, lsl #3
   2.7%    60  ldr	q3, [x7]
   0.7%    64  ubfx	x7, x6, #6, #2
  14.5%    68  ldr	q4, [x4, x7, lsl #4]
   6.1%    6c  tbl	v3.16b, {v3.16b}, v4.16b
   0.7%    70  stp	q0, q1, [x3]
   1.2%    74  stp	q2, q3, [x3, #32]
   0.7%    78  ldrb	w6, [x5, x6]
           7c  add	x0, x0, x6, lsl #3
   2.0%    80  add	x2, x2, #0x1
           84  add	x3, x3, #0x40
   1.4%    88  sub	x1, x1, #0x1
   2.0%    8c  cmp	x1, #0x0
           90  b.ne	0x8
           94  mov	x6, #0x0
           98  mov	x0, x6

--- 0.6% of the CPU time: a kernel of 324 instructions, run by <runtime::parquet::content::Content>::copy_to
           50  ldr	x6, [x13, x6, lsl #3]
   1.0%    54  and	x7, x6, x5, lsr #8
   1.0%    58  ubfx	x9, x6, #32, #16
           5c  add	x7, x7, x9
           60  lsr	x6, x6, #56
           64  sub	x9, x4, x7
   3.0%    68  add	x15, x10, x8
           6c  tst	x5, #0x3
   1.0%    70  csel	x5, x9, x15, ne
   1.0%    74  cmp	x7, #0x11
           78  b.cc	0x2dc
   2.0%    7c  ldur	q5, [x5, #1]
   3.9%    80  str	q5, [x4]
           84  ldur	q5, [x5, #17]
   2.9%    88  str	q5, [x4, #16]
   1.0%    8c  ldur	q5, [x5, #33]
   4.0%    90  str	q5, [x4, #32]
           94  ldur	q5, [x5, #49]
   6.0%    98  str	q5, [x4, #48]
           9c  add	x8, x8, x2
   2.0%    a0  add	x4, x4, x6
           a4  ldr	w2, [x10, x8]
           a8  and	x5, x2, #0xff
   1.0%    ac  ldr	x5, [x13, x5, lsl #3]
            ...
           c4  add	x9, x10, x8
           c8  tst	x2, #0x3
           cc  csel	x2, x7, x9, ne
           d0  cmp	x6, #0x11
           d4  b.cc	0x2dc
           d8  ldur	q5, [x2, #1]
   7.0%    dc  str	q5, [x4]
   2.0%    e0  ldur	q5, [x2, #17]
   5.9%    e4  str	q5, [x4, #16]
   1.0%    e8  ldur	q5, [x2, #33]
   3.0%    ec  str	q5, [x4, #32]
           f0  ldur	q5, [x2, #49]
   5.9%    f4  str	q5, [x4, #48]
           f8  mov	x8, x3
   1.0%    fc  add	x4, x4, x5
          100  b	0x34
            ...
          16c  csel	x2, x2, x3, cc
          170  str	x2, [x0, #32]
          174  mov	x5, x10
          178  mov	x6, x1
          17c  add	x9, x11, #0x3d
          180  ldp	q5, q6, [x5]
   2.0%   184  ldp	q7, q16, [x5, #32]
   3.9%   188  and	v17.16b, v5.16b, v0.16b
          18c  add	v17.16b, v17.16b, v1.16b
          190  ushr	v18.16b, v5.16b, #2
          194  add	v18.16b, v18.16b, v2.16b
            ...
          360  lsr	x3, x3, #56
          364  sub	x6, x4, x5
          368  add	x7, x10, x8
          36c  tst	x2, #0x3
          370  csel	x2, x6, x7, ne
          374  ldur	q5, [x2, #1]
  11.8%   378  sub	x2, x5, #0x1
   7.9%   37c  lsl	x2, x2, #6
          380  add	x2, x14, x2
          384  ldr	q6, [x2]
   1.0%   388  tbl	v6.16b, {v5.16b}, v6.16b
=== tpcds 59, 32 cores

--- 26.0% of the CPU time: a kernel of 356 instructions, run by <runtime::groups::Worker as runtime::sink::Sink>::batch
          214  lsr	x23, x23, x24
   0.7%   218  ldr	x24, [sp, #32]
          21c  and	x23, x23, x24
   0.6%   220  ldr	x24, 0x570
   0.9%   224  madd	x0, x23, x24, x19
   0.5%   228  ldr	w23, [x0, #56]
  20.2%   22c  ldr	w24, [x0, #56]
          230  eor	x24, x24, x1
   1.4%   234  ldrsw	x25, [x0, #60]
          238  eor	x25, x25, x6
   2.6%   23c  orr	x24, x24, x25
   0.6%   240  ldrsw	x25, [x0, #64]
          244  eor	x25, x25, x7
   1.1%   248  orr	x24, x24, x25
          24c  cmp	x23, x3
   0.6%   250  csel	x24, x3, x24, eq
          254  cbnz	x24, 0x400
  18.8%   258  cmp	x23, x3
          25c  cset	x23, eq
   0.6%   260  str	w1, [x0, #56]
   0.7%   264  str	w6, [x0, #60]
            ...
          3e8  add	x23, x24, x23
   0.7%   3ec  str	x23, [x0, #48]
   0.5%   3f0  sub	x5, x5, #0x1
          3f4  add	x4, x4, #0x1
   0.6%   3f8  cbnz	x5, 0x1dc
          3fc  b	0x414
   3.2%   400  add	x23, x0, #0x60
          404  ldr	x24, [sp]
          408  cmp	x23, x24
          40c  csel	x0, x19, x23, eq

--- 9.6% of the CPU time: a kernel of 28 instructions, run by <runtime::batch::Picked>::pick
   2.5%     0  ldr	w4, [x2]
   1.5%     4  ldr	w5, [x2, #4]
   2.2%     8  ldr	w6, [x2, #8]
   2.5%     c  ldr	w7, [x2, #12]
   2.1%    10  ldr	w8, [x2, #16]
   2.0%    14  ldr	w9, [x2, #20]
   2.3%    18  ldr	w10, [x2, #24]
   2.8%    1c  ldr	w11, [x2, #28]
   3.3%    20  ldr	w4, [x0, x4, lsl #2]
   7.6%    24  ldr	w5, [x0, x5, lsl #2]
   5.8%    28  ldr	w6, [x0, x6, lsl #2]
   7.2%    2c  ldr	w7, [x0, x7, lsl #2]
  11.4%    30  ldr	w8, [x0, x8, lsl #2]
   8.5%    34  ldr	w9, [x0, x9, lsl #2]
   7.8%    38  ldr	w10, [x0, x10, lsl #2]
   8.2%    3c  ldr	w11, [x0, x11, lsl #2]
   7.7%    40  stp	w4, w5, [x3]
   3.0%    44  stp	w6, w7, [x3, #8]
   2.3%    48  stp	w8, w9, [x3, #16]
   1.2%    4c  stp	w10, w11, [x3, #24]
   2.2%    50  add	x2, x2, #0x20
   1.0%    54  add	x3, x3, #0x20
   0.7%    58  sub	x1, x1, #0x1
   1.8%    5c  cmp	x1, #0x0
   2.4%    60  b.ne	0x0
           64  mov	x4, #0x0
           68  mov	x0, x4
           6c  ret

--- 6.7% of the CPU time: a kernel of 124 instructions, run by <runtime::groups::Collector>::partition
           34  ldr	x7, [x2, #48]
           38  ldr	x8, [x2, #56]
           3c  mov	x4, x1
           40  cbz	x4, 0x110
           44  mov	x3, x0
           48  ldr	w0, [x3, #56]
   5.9%    4c  cbz	x0, 0x104
           50  ldr	w0, [x3, #56]
   3.2%    54  ldrsw	x1, [x3, #60]
           58  ldrsw	x2, [x3, #64]
   0.9%    5c  ldr	w10, [x3, #68]
           60  ldr	x11, [x3]
            ...
           a0  mul	w25, w25, w6
           a4  eor	w25, w25, w25, lsr #15
           a8  mul	w25, w25, w9
           ac  lsr	x25, x25, x7
           b0  and	x25, x25, x8
           b4  ldr	x26, [x5, x25, lsl #3]
   6.9%    b8  str	w0, [x26, #56]
   3.3%    bc  str	w1, [x26, #60]
   3.7%    c0  str	w2, [x26, #64]
   6.3%    c4  str	w10, [x26, #68]
   4.6%    c8  str	x11, [x26]
   2.1%    cc  str	w12, [x26, #72]
   0.5%    d0  str	x13, [x26, #8]
   1.9%    d4  str	w14, [x26, #76]
   0.7%    d8  str	x15, [x26, #16]
   0.5%    dc  str	w16, [x26, #80]
   1.8%    e0  str	x17, [x26, #24]
   7.4%    e4  str	w19, [x26, #84]
  12.5%    e8  str	x20, [x26, #32]
   4.7%    ec  str	w21, [x26, #88]
   2.1%    f0  str	x22, [x26, #40]
   3.7%    f4  str	w23, [x26, #92]
   5.1%    f8  str	x24, [x26, #48]
   9.8%    fc  add	x0, x26, #0x60
          100  str	x0, [x5, x25, lsl #3]
   0.9%   104  sub	x4, x4, #0x1
          108  add	x3, x3, #0x60
=== clickbench 18, 32 cores

--- 32.6% of the CPU time: a kernel of 236 instructions, run by <runtime::groups::Worker as runtime::sink::Sink>::batch
          1ac  ldr	x19, [x19]
          1b0  add	x20, x5, x3, lsl #4
          1b4  ldr	x20, [x20, #8]
          1b8  lsr	x21, x1, x9
          1bc  and	x21, x21, x10
          1c0  ldr	x22, [x7, x21, lsl #3]
   8.9%   1c4  str	w1, [x22, #24]
   5.4%   1c8  str	x17, [x22]
          1cc  str	x19, [x22, #8]
   1.5%   1d0  str	x20, [x22, #16]
   9.2%   1d4  str	w14, [x22, #28]
  16.2%   1d8  add	x17, x22, #0x8
          1dc  mov	x0, x19
          1e0  and	x19, x0, #0xffffffff
          1e4  cmp	x19, x15
          1e8  cset	x19, hi
          1ec  lsr	x1, x1, x12
          1f0  add	x1, x11, x1, lsl #4
          1f4  stp	x17, x1, [x6]
  22.3%   1f8  add	x6, x6, x19, lsl #4
          1fc  add	x1, x22, #0x20
          200  str	x1, [x7, x21, lsl #3]
   6.5%   204  sub	x4, x4, #0x1
          208  add	x3, x3, #0x1
          20c  cbnz	x4, 0x1a0
          210  ldr	x0, [x2, #200]
            ...
          24c  ldp	x11, x12, [x7]
          250  mov	x0, x11
          254  sub	x11, x12, x0
          258  cmp	x3, x11
          25c  b.hi	0x2a4
          260  str	x0, [x6, #8]
   3.2%   264  add	x11, x0, x3
          268  str	x11, [x7]
   1.7%   26c  add	x1, x16, x10
          270  ldp	q0, q1, [x1]
   2.4%   274  ldp	q2, q3, [x1, #32]
   1.8%   278  stp	q0, q1, [x0]
   6.1%   27c  stp	q2, q3, [x0, #32]
   6.1%   280  add	x1, x1, #0x40
          284  add	x0, x0, #0x40
          288  sub	x3, x3, #0x40
          28c  cmp	x3, #0x0

--- 11.1% of the CPU time: a kernel of 376 instructions, run by <runtime::groups::Worker as runtime::sink::Sink>::batch
          1f8  ldr	x3, [sp]
          1fc  and	x1, x1, x3
   0.6%   200  ldr	x3, 0x560
          204  madd	x4, x1, x3, x22
   0.6%   208  mov	x8, x0
   0.9%   20c  ldr	w0, [x4, #28]
  46.7%   210  ldr	w1, [x4, #24]
          214  eor	x1, x1, x8
   0.6%   218  ldr	x26, [x4]
          21c  eor	x26, x26, x14
   4.9%   220  orr	x1, x1, x26
   0.6%   224  ldr	x26, [x4, #8]
          228  eor	x26, x26, x6
   0.6%   22c  orr	x1, x1, x26
          230  cmp	x0, x5
          234  csel	x1, x5, x1, eq
          238  mov	x12, x0
   0.6%   23c  cbnz	x1, 0x380
   5.8%   240  ldr	x0, [x4, #16]
          244  cmp	x12, x5
   0.6%   248  csel	x7, x9, x0, eq
          24c  and	x3, x6, #0xffffffff
            ...
          2a8  add	x0, x0, #0x40
          2ac  add	x1, x1, #0x40
          2b0  sub	x3, x3, #0x40
          2b4  cmp	x3, #0x40
          2b8  b.hi	0x278
          2bc  ldp	q6, q7, [x0]
   3.2%   2c0  ldp	q16, q17, [x0, #32]
   2.4%   2c4  ldp	q18, q19, [x1]
          2c8  ldp	q20, q21, [x1, #32]
          2cc  eor	v6.16b, v6.16b, v18.16b
          2d0  eor	v7.16b, v7.16b, v19.16b
            ...
          308  orr	v6.16b, v6.16b, v7.16b
          30c  orr	v6.16b, v0.16b, v6.16b
          310  fmov	x26, d6
          314  mov	x27, v6.d[1]
          318  orr	x26, x26, x27
          31c  cbnz	x26, 0x380
   3.4%   320  cmp	x12, x5
          324  cset	x1, eq
          328  str	w8, [x4, #24]
          32c  str	x14, [x4]
            ...
   1.1%   3e8  add	x12, x0, x3
          3ec  str	x12, [x8]
   0.6%   3f0  add	x1, x5, x11
          3f4  ldp	q0, q1, [x1]
          3f8  ldp	q2, q3, [x1, #32]
          3fc  stp	q0, q1, [x0]
   3.0%   400  stp	q2, q3, [x0, #32]
   3.7%   404  add	x1, x1, #0x40
          408  add	x0, x0, #0x40
          40c  sub	x3, x3, #0x40
          410  cmp	x3, #0x0

--- 8.5% of the CPU time: a kernel of 34 instructions, run by <runtime::groups::Collector>::partition
            4  ldr	x6, [x2, #48]
            8  ldr	x7, [x2, #56]
            c  mov	x4, x1
           10  cbz	x4, 0x68
           14  mov	x3, x0
   0.8%    18  ldr	w0, [x3, #28]
  33.3%    1c  cbz	x0, 0x5c
           20  ldr	w0, [x3, #24]
   0.8%    24  ldr	x1, [x3]
           28  ldr	x2, [x3, #8]
           2c  ldr	x8, [x3, #16]
   0.6%    30  ldr	w9, [x3, #28]
           34  lsr	x10, x0, x6
           38  and	x10, x10, x7
           3c  ldr	x11, [x5, x10, lsl #3]
   8.1%    40  str	w0, [x11, #24]
  13.6%    44  str	x1, [x11]
   3.6%    48  str	x2, [x11, #8]
   1.4%    4c  str	x8, [x11, #16]
           50  str	w9, [x11, #28]
  21.5%    54  add	x0, x11, #0x20
           58  str	x0, [x5, x10, lsl #3]
  14.6%    5c  sub	x4, x4, #0x1
           60  add	x3, x3, #0x20
           64  cbnz	x4, 0x18
           68  mov	x0, #0x0
=== clickbench 5, 32 cores

--- 24.9% of the CPU time: a kernel of 48 instructions, run by <runtime::groups::Collector>::partition
            c  ldr	x7, [x2, #48]
           10  ldr	x8, [x2, #56]
           14  mov	x4, x1
           18  cbz	x4, 0x74
           1c  mov	x3, x0
   1.2%    20  ldr	w0, [x3, #8]
  25.7%    24  cbz	x0, 0x68
   1.3%    28  ldr	w0, [x3, #8]
   1.7%    2c  ldr	x1, [x3]
           30  lsr	x2, x1, #32
            ...
           40  mul	w2, w2, w6
           44  eor	w2, w2, w2, lsr #15
           48  mul	w2, w2, w9
           4c  lsr	x2, x2, x7
   0.8%    50  and	x2, x2, x8
   0.8%    54  ldr	x10, [x5, x2, lsl #3]
  28.8%    58  str	w0, [x10, #8]
  13.8%    5c  str	x1, [x10]
   1.0%    60  add	x0, x10, #0x10
           64  str	x0, [x5, x2, lsl #3]
  20.6%    68  sub	x4, x4, #0x1
           6c  add	x3, x3, #0x10
   1.2%    70  cbnz	x4, 0x20
           74  mov	x0, #0x0

--- 22.2% of the CPU time: a kernel of 112 instructions, run by <runtime::groups::Worker as runtime::sink::Sink>::batch
          118  mov	x3, #0x0
   1.2%   11c  ldr	w0, [x9, x3, lsl #2]
          120  ldr	x1, [x6, x3, lsl #3]
          124  lsr	x0, x0, x7
   0.7%   128  and	x0, x0, x8
          12c  ldr	x2, [x5, x0, lsl #3]
  23.3%   130  str	w10, [x2, #8]
  16.9%   134  str	x1, [x2]
   2.6%   138  add	x1, x2, #0x10
          13c  str	x1, [x5, x0, lsl #3]
  48.5%   140  sub	x4, x4, #0x1
          144  add	x3, x3, #0x1
   0.9%   148  cbnz	x4, 0x11c
          14c  mov	x0, #0x0

--- 17.0% of the CPU time: a kernel of 96 instructions, run by <runtime::groups::Shared>::grow
           30  ldr	x12, [x2, #64]
           34  ldr	x13, [x2, #48]
           38  mov	x3, x1
           3c  cbz	x3, 0xe0
           40  mov	x4, x0
   1.6%    44  ldr	w16, [x4, #8]
  15.9%    48  cbz	x16, 0xb0
   2.0%    4c  ldr	w16, [x4, #8]
   1.9%    50  ldr	x17, [x4]
           54  lsr	x19, x17, #32
   0.6%    58  mul	w20, w17, w9
            ...
           64  mul	w19, w19, w9
   0.9%    68  eor	w19, w19, w19, lsr #15
   0.9%    6c  mul	w19, w19, w14
           70  lsr	x20, x19, x13
           74  cmp	x20, x12
           78  b.ne	0xb0
  14.3%    7c  lsr	x19, x19, x10
   1.8%    80  and	x19, x19, x11
           84  add	x0, x6, x19, lsl #4
   1.5%    88  mov	x1, x16
   1.5%    8c  mov	x5, x17
   2.4%    90  ldr	w16, [x0, #8]
  19.3%    94  cbz	x16, 0xd0
   3.3%    98  ldr	w16, [x0, #8]
           9c  cmp	x16, x1
  10.5%    a0  b.ne	0xc0
   5.1%    a4  ldr	x16, [x0]
   0.6%    a8  cmp	x16, x5
           ac  b.ne	0xc0
   0.6%    b0  sub	x3, x3, #0x1
            ...
           bc  b	0xe0
   0.9%    c0  add	x16, x0, #0x10
           c4  cmp	x16, x7
   0.9%    c8  csel	x0, x6, x16, eq
           cc  b	0x90
   0.5%    d0  str	w1, [x0, #8]
   9.3%    d4  str	x5, [x0]
   1.1%    d8  add	x8, x8, x15
           dc  b	0xb0
           e0  str	x8, [x2, #32]
```

## Counters on 32 cores (2026-12-29)

ClickBench 5 with `41163dcf`, from `perf stat -r 10` on the m9g.8xlarge, measured by Kuba's other session. The L2 misses and the cycles that wait are averages of two runs.

| | 16 cores | 32 cores |
|---|---|---|
| Time on the clock, ms | 90.4 | 78.5 |
| CPU time, ms | 1,044 | 1,574 |
| Instructions, million | 7,548 | 7,566 |
| Cycles, million | 3,462 | 5,017 |
| L2 misses, million | 87.1 | 82.4 |
| Cycles that wait for memory, million | 547 | 1,523 |
| L2 TLB refills, million | 0.16 | 0.22 |

- **The work is the same, but each access to memory takes longer:** about 6 cycles of waiting for each L2 miss with 16 cores, and 18 with 32.
- **It isn't the TLB, and not the size of pages.** Nearly all of the memory is in pages of 2 MB already.
- **87M misses are 5.6 GB, or 56 bytes for each of the 100M rows,** although a user id has 8. So what should help is moving less data: smaller rows in partitions, such as leaving out the bits of the hash that the partition already says, writing whole cache lines without reading them first, and fewer passes.
- **Taking less memory for groups** (`41163dcf`) made Q5 and Q16 9% faster with 32 cores, with half of the system time. From 16 to 32 cores, they only get 1.15 and 1.20 times as fast, instead of 1.10 and 1.15.

**A second reason: opening the files.** The process takes 78.5 ms, but the query itself 56. For Q18, it's 26 and 7.7 ms. The rest is mostly opening 100 Parquet files, which takes 18 ms on 8 cores as well (`EXPLAIN` with 1, 10 and 100 files: 2.5, 4.0 and 21.0 ms), with only about 7 ms of CPU time. So it mostly waits. That's a quarter of Q5, and more cores don't help.
