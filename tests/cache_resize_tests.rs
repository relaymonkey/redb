//! `Database::set_cache_size()`: resizing the cache of an open database frees memory without losing
//! data, including the pages non-durable commits leave in memory.

#[cfg(feature = "experimental-api-5")]
use redb::ReadableTable;
use redb::backends::InMemoryBackend;
use redb::{Database, Durability, ReadableDatabase, StorageBackend, StorageError, TableDefinition};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("x");

const VALUE_LEN: usize = 1000;
const ROWS: u64 = 2000;
const LARGE_CACHE: usize = 64 * 1024 * 1024;
const SMALL_CACHE: usize = 256 * 1024;

fn value(key: u64) -> Vec<u8> {
    vec![key as u8; VALUE_LEN]
}

fn create_tempfile() -> tempfile::NamedTempFile {
    if cfg!(target_os = "wasi") {
        tempfile::NamedTempFile::new_in("/tmp").unwrap()
    } else {
        tempfile::NamedTempFile::new().unwrap()
    }
}

fn insert(db: &Database, keys: impl Iterator<Item = u64>, durability: Durability) {
    let mut txn = db.begin_write().unwrap();
    txn.set_durability(durability).unwrap();
    {
        let mut table = txn.open_table(TABLE).unwrap();
        for key in keys {
            table.insert(key, value(key).as_slice()).unwrap();
        }
    }
    txn.commit().unwrap();
}

fn assert_rows(db: &Database, keys: impl Iterator<Item = u64>) {
    let txn = db.begin_read().unwrap();
    let table = txn.open_table(TABLE).unwrap();
    for key in keys {
        assert_eq!(table.get(key).unwrap().unwrap().value(), value(key));
    }
}

// Pulls every row through the read cache
fn read_all(db: &Database) {
    assert_rows(db, 0..ROWS);
}

#[test]
fn shrink_frees_memory_and_keeps_data() {
    let tmpfile = create_tempfile();
    let db = Database::builder()
        .set_cache_size(LARGE_CACHE)
        .create(tmpfile.path())
        .unwrap();
    insert(&db, 0..ROWS, Durability::Immediate);
    read_all(&db);
    assert!(db.cache_stats().used_bytes() > SMALL_CACHE);

    db.set_cache_size(SMALL_CACHE).unwrap();
    assert!(db.cache_stats().used_bytes() <= SMALL_CACHE);
    read_all(&db);
    // The cache stays under the new limit as reads refill it
    assert!(db.cache_stats().used_bytes() <= SMALL_CACHE);

    db.set_cache_size(LARGE_CACHE).unwrap();
    read_all(&db);
    assert!(db.cache_stats().used_bytes() > SMALL_CACHE);
    assert!(db.cache_stats().used_bytes() <= LARGE_CACHE);
}

#[test]
fn shrink_with_non_durable_commits_keeps_them() {
    let tmpfile = create_tempfile();
    let db = Database::builder()
        .set_cache_size(LARGE_CACHE)
        .create(tmpfile.path())
        .unwrap();
    let durable = 0..ROWS / 2;
    let non_durable = ROWS / 2..ROWS;
    insert(&db, durable.clone(), Durability::Immediate);
    for key in non_durable.clone() {
        insert(&db, key..key + 1, Durability::None);
    }
    assert_rows(&db, durable.clone());
    assert!(db.cache_stats().used_bytes() > SMALL_CACHE);

    db.set_cache_size(SMALL_CACHE).unwrap();
    assert!(db.cache_stats().used_bytes() <= SMALL_CACHE);
    read_all(&db);

    // A crash now loses only what was never durable: the file opens and holds the durable rows
    let crash_image = std::fs::read(tmpfile.path()).unwrap();
    let crashed = create_tempfile();
    std::fs::write(crashed.path(), crash_image).unwrap();
    {
        let mut recovered = Database::create(crashed.path()).unwrap();
        assert!(recovered.check_integrity().unwrap());
        assert_rows(&recovered, durable.clone());
        let txn = recovered.begin_read().unwrap();
        let table = txn.open_table(TABLE).unwrap();
        for key in non_durable.clone() {
            if let Some(found) = table.get(key).unwrap() {
                assert_eq!(found.value(), value(key));
            }
        }
    }

    // The non-durable commits are still live, and a clean close makes them durable
    insert(&db, ROWS..ROWS + 1, Durability::None);
    read_all(&db);
    drop(db);
    let db = Database::open(tmpfile.path()).unwrap();
    assert_rows(&db, 0..ROWS + 1);
}

#[test]
fn shrink_to_zero_and_tiny_sizes() {
    let tmpfile = create_tempfile();
    let db = Database::builder()
        .set_cache_size(LARGE_CACHE)
        .create(tmpfile.path())
        .unwrap();
    insert(&db, 0..ROWS / 2, Durability::Immediate);
    insert(&db, ROWS / 2..ROWS, Durability::None);
    read_all(&db);

    for size in [0, 1, 4096, 0] {
        db.set_cache_size(size).unwrap();
        assert!(db.cache_stats().used_bytes() <= size);
        read_all(&db);
        assert!(db.cache_stats().used_bytes() <= size);
        // Writing, durably and not, works against a cache of any size
        insert(&db, ROWS..ROWS + 1, Durability::None);
        insert(&db, ROWS + 1..ROWS + 2, Durability::Immediate);
        assert_rows(&db, 0..ROWS + 2);
    }

    db.set_cache_size(LARGE_CACHE).unwrap();
    read_all(&db);
    assert!(db.cache_stats().used_bytes() > SMALL_CACHE);
}

#[test]
fn repeated_shrink_and_grow_cycles() {
    let tmpfile = create_tempfile();
    let db = Database::builder()
        .set_cache_size(LARGE_CACHE)
        .create(tmpfile.path())
        .unwrap();
    insert(&db, 0..ROWS, Durability::Immediate);

    for cycle in 0..20u64 {
        read_all(&db);
        let size = if cycle.is_multiple_of(2) {
            SMALL_CACHE
        } else {
            SMALL_CACHE / 8
        };
        db.set_cache_size(size).unwrap();
        assert!(db.cache_stats().used_bytes() <= size);
        db.set_cache_size(LARGE_CACHE).unwrap();
        insert(&db, cycle..cycle + 1, Durability::None);
    }
    drop(db);
    let db = Database::open(tmpfile.path()).unwrap();
    assert_rows(&db, 0..ROWS);
}

#[test]
fn shrink_while_readers_and_a_writer_run() {
    let tmpfile = create_tempfile();
    let db = Arc::new(
        Database::builder()
            .set_cache_size(LARGE_CACHE)
            .create(tmpfile.path())
            .unwrap(),
    );
    insert(&db, 0..ROWS, Durability::Immediate);
    let stop = Arc::new(AtomicBool::new(false));

    let readers: Vec<_> = (0..3)
        .map(|_| {
            let db = db.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    read_all(&db);
                }
            })
        })
        .collect();
    let writer = {
        let db = db.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            let mut next = ROWS;
            while !stop.load(Ordering::Relaxed) {
                let durability = if next.is_multiple_of(4) {
                    Durability::Immediate
                } else {
                    Durability::None
                };
                insert(&db, next..next + 1, durability);
                next += 1;
            }
            next
        })
    };

    for cycle in 0..50usize {
        let size = [SMALL_CACHE, 0, SMALL_CACHE / 4, LARGE_CACHE][cycle % 4];
        db.set_cache_size(size).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for reader in readers {
        reader.join().unwrap();
    }
    let written = writer.join().unwrap();

    db.set_cache_size(SMALL_CACHE).unwrap();
    assert!(db.cache_stats().used_bytes() <= SMALL_CACHE);
    assert_rows(&db, 0..written);
    drop(db);
    let db = Database::open(tmpfile.path()).unwrap();
    assert_rows(&db, 0..written);
}

#[derive(Debug)]
struct FailingWritesBackend {
    inner: InMemoryBackend,
    fail_writes: Arc<AtomicBool>,
}

impl StorageBackend for FailingWritesBackend {
    fn len(&self) -> Result<u64, std::io::Error> {
        self.inner.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), std::io::Error> {
        self.inner.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), std::io::Error> {
        self.inner.set_len(len)
    }

    fn sync_data(&self) -> Result<(), std::io::Error> {
        self.inner.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), std::io::Error> {
        if self.fail_writes.load(Ordering::Acquire) {
            return Err(std::io::Error::other("write failed"));
        }
        self.inner.write(offset, data)
    }
}

// Pages that cannot be written out stay in memory: a failed shrink reports the failure and loses
// nothing
#[test]
fn shrink_reports_a_failed_writeback() {
    let fail_writes = Arc::new(AtomicBool::new(false));
    let backend = FailingWritesBackend {
        inner: InMemoryBackend::new(),
        fail_writes: fail_writes.clone(),
    };
    let db = Database::builder()
        .set_cache_size(LARGE_CACHE)
        .create_with_backend(backend)
        .unwrap();
    insert(&db, 0..ROWS, Durability::None);
    let buffered = db.cache_stats().used_bytes();
    assert!(buffered > SMALL_CACHE);
    fail_writes.store(true, Ordering::Release);

    assert!(matches!(
        db.set_cache_size(SMALL_CACHE),
        Err(StorageError::Io(_))
    ));
    // The page whose write failed is still buffered, and only read-cache pages were dropped
    assert!(db.cache_stats().used_bytes() > SMALL_CACHE);
    assert!(matches!(
        db.set_cache_size(SMALL_CACHE),
        Err(StorageError::PreviousIo)
    ));
}
