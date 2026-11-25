//! The cost a long read leaves behind: while it is held, every page the writers free stays in
//! the freed tables, and once it drops the next durable commit returns them to the allocator.
//! This measures the durable commits that follow the drop.
//!
//! `REDB_BENCH_FREED_GIB` (default 4) sets how much the held read pins: the table is filled
//! with that much data and then rewritten under the read.

use redb::{Database, ReadableDatabase, TableDefinition};
use redb_bench::benchmark_dir;
use std::time::{Duration, Instant};

const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("x");
const LOG: TableDefinition<u64, u64> = TableDefinition::new("log");
// One value per 4 KiB page, so a GiB is about 260k freed pages
const VALUE_SIZE: usize = 3_000;
const BATCH: u64 = 20_000;
const AFTER_COMMITS: u64 = 2_000;

fn write_all(db: &Database, values: u64, fill: u8) -> Duration {
    let value = vec![fill; VALUE_SIZE];
    let mut slowest = Duration::ZERO;
    for start in (0..values).step_by(BATCH as usize) {
        let txn = db.begin_write().unwrap();
        {
            let mut table = txn.open_table(TABLE).unwrap();
            for i in start..(start + BATCH).min(values) {
                table.insert(i, value.as_slice()).unwrap();
            }
        }
        let begin = Instant::now();
        txn.commit().unwrap();
        slowest = slowest.max(begin.elapsed());
    }
    slowest
}

fn log_commit(db: &Database, key: u64) -> Duration {
    let begin = Instant::now();
    let txn = db.begin_write().unwrap();
    txn.open_table(LOG).unwrap().insert(key, key).unwrap();
    txn.commit().unwrap();
    begin.elapsed()
}

fn main() {
    let gib: f64 = std::env::var("REDB_BENCH_FREED_GIB")
        .map(|v| v.parse().unwrap())
        .unwrap_or(4.0);
    let values = (gib * (1u64 << 30) as f64 / 4096.0) as u64;
    let tmpfile = tempfile::NamedTempFile::new_in(benchmark_dir()).unwrap();
    let db = Database::builder().create(tmpfile.path()).unwrap();

    write_all(&db, values, 1);
    for key in 0..100 {
        log_commit(&db, key);
    }
    let mut baseline: Vec<Duration> = (100..1100).map(|key| log_commit(&db, key)).collect();
    baseline.sort();

    let read = db.begin_read().unwrap();
    let held_commit_max = write_all(&db, values, 2);
    let len_held = std::fs::metadata(tmpfile.path()).unwrap().len();
    drop(read);

    let start = Instant::now();
    let after: Vec<Duration> = (0..AFTER_COMMITS)
        .map(|i| log_commit(&db, 10_000 + i))
        .collect();
    let total = start.elapsed();
    let slow = after
        .iter()
        .filter(|d| **d > baseline[baseline.len() * 99 / 100] * 4)
        .count();
    let mut sorted = after.clone();
    sorted.sort();

    println!("freed_gib={gib} values={values} held_file_bytes={len_held}");
    println!(
        "baseline log commit p50={:?} p99={:?}; max data commit under the read={:?}",
        baseline[baseline.len() / 2],
        baseline[baseline.len() * 99 / 100],
        held_commit_max
    );
    println!(
        "after the drop: first={:?} max={:?} p50={:?} p99={:?} slow(>4x baseline p99)={slow} \
         total for {AFTER_COMMITS} commits={total:?}",
        after[0],
        sorted[sorted.len() - 1],
        sorted[sorted.len() / 2],
        sorted[sorted.len() * 99 / 100],
    );
    let first: Vec<String> = after
        .iter()
        .take(12)
        .map(|d| format!("{:.1}", d.as_secs_f64() * 1000.0))
        .collect();
    println!("first commits (ms): {}", first.join(" "));

    // The space comes back: rewriting the table reuses the freed pages instead of growing
    write_all(&db, values, 3);
    let len_rewritten = std::fs::metadata(tmpfile.path()).unwrap().len();
    println!("file bytes after another rewrite={len_rewritten} (held {len_held})");
}
