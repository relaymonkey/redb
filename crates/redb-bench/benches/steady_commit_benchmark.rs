//! Durable-commit latency in steady state: (a) no backlog, each commit rewrites a few rows; (b) a
//! small backlog, a read held over 50 commits then dropped, repeatedly; (c) a backlog larger than
//! one commit's floor, a read held over 400 commits of 1000 rows each.

use redb::{Database, ReadableDatabase, TableDefinition};
use redb_bench::benchmark_dir;
use std::time::{Duration, Instant};

const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("x");
const VALUE_SIZE: usize = 3_000;
const ROWS: u64 = 262_144;

fn commit(db: &Database, rows: u64, seed: &mut u64) -> Duration {
    let value = vec![(*seed & 0xff) as u8; VALUE_SIZE];
    let begin = Instant::now();
    let txn = db.begin_write().unwrap();
    {
        let mut table = txn.open_table(TABLE).unwrap();
        for _ in 0..rows {
            *seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            table
                .insert((*seed >> 33) % ROWS, value.as_slice())
                .unwrap();
        }
    }
    txn.commit().unwrap();
    begin.elapsed()
}

fn report(name: &str, mut d: Vec<Duration>) {
    d.sort();
    println!(
        "{name}: n={} p50={:?} p99={:?} max={:?}",
        d.len(),
        d[d.len() / 2],
        d[d.len() * 99 / 100],
        d[d.len() - 1]
    );
}

fn main() {
    let tmpfile = tempfile::NamedTempFile::new_in(benchmark_dir()).unwrap();
    let db = Database::builder().create(tmpfile.path()).unwrap();
    let value = vec![0u8; VALUE_SIZE];
    for start in (0..ROWS).step_by(20_000) {
        let txn = db.begin_write().unwrap();
        {
            let mut table = txn.open_table(TABLE).unwrap();
            for i in start..(start + 20_000).min(ROWS) {
                table.insert(i, value.as_slice()).unwrap();
            }
        }
        txn.commit().unwrap();
    }
    let mut seed = 1;
    for _ in 0..200 {
        commit(&db, 10, &mut seed);
    }

    report(
        "(a) no backlog, 10 rows/commit",
        (0..5000).map(|_| commit(&db, 10, &mut seed)).collect(),
    );

    let mut b = vec![];
    for _ in 0..40 {
        let read = db.begin_read().unwrap();
        for _ in 0..50 {
            b.push(commit(&db, 100, &mut seed));
        }
        drop(read);
        for _ in 0..50 {
            b.push(commit(&db, 100, &mut seed));
        }
    }
    report("(b) small backlog, read over 50 commits of 100 rows", b);

    let mut c = vec![];
    for _ in 0..3 {
        let read = db.begin_read().unwrap();
        for _ in 0..400 {
            c.push(commit(&db, 1000, &mut seed));
        }
        drop(read);
        for _ in 0..100 {
            c.push(commit(&db, 10, &mut seed));
        }
    }
    report(
        "(c) backlog past the floor, read over 400 commits of 1000 rows",
        c,
    );
    println!(
        "file bytes={}",
        std::fs::metadata(tmpfile.path()).unwrap().len()
    );
}
