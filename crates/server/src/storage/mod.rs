mod archive;
pub(crate) use archive::ArchiveQuery;
mod batch;
mod records;

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use forge_protocol::{EventEnvelope, HistoryPage, SessionMeta};
use rusqlite::{Connection, OpenFlags};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::engine::llm::Message;
pub(crate) use records::{Entry, apply};

const SCHEMA_VERSION: i64 = 5;

type Error = Box<dyn std::error::Error + Send + Sync>;
pub(crate) type Result<T> = std::result::Result<T, Error>;
type Work = Box<dyn FnOnce(&mut Connection) + Send>;

enum Job {
    Run(Instant, Work),
    Stop,
}

#[derive(Default)]
struct Metrics {
    writes: AtomicU64,
    wait_us: AtomicU64,
    work_us: AtomicU64,
    peak: AtomicU64,
}

pub(crate) fn failure_kind(err: &(dyn std::error::Error + 'static)) -> &'static str {
    match err.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(code, _)) => match code.extended_code.get() & 255 {
            rusqlite::ffi::SQLITE_BUSY | rusqlite::ffi::SQLITE_LOCKED => "busy",
            rusqlite::ffi::SQLITE_FULL => "disk-full",
            rusqlite::ffi::SQLITE_IOERR => "io",
            rusqlite::ffi::SQLITE_CORRUPT | rusqlite::ffi::SQLITE_NOTADB => "corrupt",
            _ => "sqlite",
        },
        _ => "record",
    }
}

struct Reader {
    connection: Arc<Mutex<Connection>>,
    available: Arc<Semaphore>,
}

impl Reader {
    fn open(path: &Path) -> Result<Self> {
        let reader = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        reader.busy_timeout(Duration::from_secs(5))?;
        reader.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-2048;")?;
        Ok(Self {
            connection: Arc::new(Mutex::new(reader)),
            available: Arc::new(Semaphore::new(1)),
        })
    }

    async fn read<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let slot = self.available.clone().acquire_owned().await?;
        let reader = self.connection.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let db = reader.lock().map_err(|_| "SQLite reader stopped")?;
            job(&db)
        })
        .await?
    }
}

pub(crate) struct Database {
    tx: mpsc::Sender<Job>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    metrics: Arc<Metrics>,
    history: Reader,
    memory: Reader,
    pub instance: String,
}

type RestoredSessions = Vec<(SessionMeta, bool)>;

impl Database {
    pub fn open(dir: &Path) -> Result<(Arc<Self>, RestoredSessions)> {
        let path = dir.join("forge.db");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(&path)?;
        if !file.metadata()?.is_file() {
            return Err("invalid session database".into());
        }
        drop(file);
        let mut db = Connection::open(&path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        let version = db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
        if version == 0 {
            if db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                r.get::<_, bool>(0)
            })? {
                return Err("unversioned nonempty session database".into());
            }
        } else if version == SCHEMA_VERSION {
            db.prepare("SELECT id,meta,seq,turn FROM sessions LIMIT 0")?;
        } else {
            return Err(format!("unsupported session database version {version}").into());
        }
        db.execute_batch("PRAGMA page_size=4096; PRAGMA foreign_keys=ON;")?;
        let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err("SQLite WAL unavailable for the session directory".into());
        }
        db.execute_batch(
            "PRAGMA synchronous=FULL; PRAGMA cache_size=-4096;
                          PRAGMA wal_autocheckpoint=1000;",
        )?;
        if version == 0 {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        let sessions = records::restore(&mut db)?;
        let history = Reader::open(&path)?;
        let memory = Reader::open(&path)?;
        let (tx, mut rx) = mpsc::channel::<Job>(64);
        let metrics = Arc::new(Metrics::default());
        let stats = metrics.clone();
        let worker = std::thread::Builder::new()
            .name("forge-sqlite".into())
            .spawn(move || {
                while let Some(job) = rx.blocking_recv() {
                    match job {
                        Job::Run(queued, work) => {
                            let start = Instant::now();
                            stats
                                .wait_us
                                .fetch_max(queued.elapsed().as_micros() as u64, Ordering::Relaxed);
                            stats.peak.fetch_max(rx.len() as u64 + 1, Ordering::Relaxed);
                            work(&mut db);
                            stats
                                .work_us
                                .fetch_max(start.elapsed().as_micros() as u64, Ordering::Relaxed);
                            stats.writes.fetch_add(1, Ordering::Relaxed);
                        }
                        Job::Stop => rx.close(),
                    }
                }
            })?;
        let database = Self {
            tx,
            metrics,
            worker: Mutex::new(Some(worker)),
            history,
            memory,
            instance: uuid::Uuid::new_v4().to_string(),
        };
        Ok((Arc::new(database), sessions))
    }

    pub fn diagnostics(&self, dir: &Path) -> String {
        let wal = dir.join("forge.db-wal").metadata().map_or(0, |m| m.len());
        format!(
            "SQLite WAL: {} KiB, jobs {}, queued {}, peak {}, max wait {} µs, max write {} µs",
            wal / 1024,
            self.metrics.writes.load(Ordering::Relaxed),
            self.tx.max_capacity() - self.tx.capacity(),
            self.metrics.peak.load(Ordering::Relaxed),
            self.metrics.wait_us.load(Ordering::Relaxed),
            self.metrics.work_us.load(Ordering::Relaxed)
        )
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.tx
            .send(Job::Stop)
            .await
            .map_err(|_| "SQLite writer stopped unexpectedly")?;
        let handle = self.worker.lock().unwrap().take();
        if let Some(worker) = handle {
            tokio::task::spawn_blocking(move || {
                worker.join().map_err(|_| "SQLite writer panicked")
            })
            .await??;
        }
        Ok(())
    }

    pub async fn write<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Job::Run(
                Instant::now(),
                Box::new(move |db| {
                    let _ = tx.send(job(db));
                }),
            ))
            .await
            .map_err(|_| "SQLite writer stopped")?;
        rx.await?
    }

    pub(crate) fn blocking<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        let queued = Instant::now();
        let mut work = Job::Run(
            queued,
            Box::new(move |db| {
                let _ = tx.send(job(db));
            }),
        );
        loop {
            match self.tx.try_send(work) {
                Ok(()) => break,
                Err(mpsc::error::TrySendError::Full(pending))
                    if queued.elapsed() < Duration::from_secs(5) =>
                {
                    work = pending;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return Err("SQLite writer stopped or busy".into()),
            }
        }
        rx.recv()?
    }

    pub fn create(&self, meta: SessionMeta) -> Result<()> {
        self.blocking(move |db| records::create(db, meta))
    }

    pub async fn delete(
        &self,
        id: String,
        on_deleted: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        self.write(move |db| {
            if db.execute("DELETE FROM sessions WHERE id=?1", [&id])? != 1 {
                return Err("missing session during deletion".into());
            }
            on_deleted();
            Ok(())
        })
        .await
    }

    pub async fn request(&self, id: String, key: String) -> Result<Option<(u64, String)>> {
        self.history
            .read(move |db| {
                let mut stmt = db.prepare_cached(
                    "SELECT t.start,e.first,e.kind,e.payload FROM receipts t LEFT JOIN events e
                 ON e.session=t.session AND e.seq=t.start WHERE t.session=? AND t.request_id=?",
                )?;
                let mut rows = stmt.query([id, key])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let start: u64 = row.get(0)?;
                if start == 0 || row.get::<_, u64>(1)? != start || row.get::<_, i64>(2)? != 0 {
                    return Err("invalid submission cursor".into());
                }
                let event: EventEnvelope = serde_json::from_slice(row.get_ref(3)?.as_blob()?)?;
                match event.kind {
                    forge_protocol::EventKind::UserMessage { text } if event.seq == start => {
                        Ok(Some((start, text)))
                    }
                    _ => Err("invalid submission record".into()),
                }
            })
            .await
    }

    pub async fn cursor(&self, id: String) -> Result<u64> {
        self.history
            .read(move |db| {
                Ok(db
                    .prepare_cached("SELECT seq FROM sessions WHERE id=?")?
                    .query_row([id], |r| r.get(0))?)
            })
            .await
    }

    pub async fn context(&self, id: String) -> Result<Vec<Message>> {
        self.memory
            .read(move |db| {
                let tx = db.unchecked_transaction()?;
                let context = records::context(&tx, &id)?;
                tx.commit()?;
                Ok(context)
            })
            .await
    }

    pub async fn events(&self, id: String, after: u64, through: u64) -> Result<Vec<EventEnvelope>> {
        self.history
            .read(move |db| records::events(db, &id, after, through, records::Read::Replay))
            .await
    }

    pub async fn page(&self, id: String, before: Option<u64>) -> Result<HistoryPage> {
        let instance = self.instance.clone();
        self.history
            .read(move |db| {
                let tx = db.unchecked_transaction()?;
                let page = records::page(&tx, &id, before, instance)?;
                tx.commit()?;
                Ok(page)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_schema_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("forge.db")).unwrap();
        db.execute_batch("CREATE TABLE original(value); INSERT INTO original VALUES(42);")
            .unwrap();
        for version in [0, 1, SCHEMA_VERSION - 1, SCHEMA_VERSION, SCHEMA_VERSION + 1] {
            db.pragma_update(None, "user_version", version).unwrap();
            assert!(Database::open(dir.path()).is_err());
            assert_eq!(
                db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "delete"
            );
            assert_eq!(
                db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                version
            );
            assert_eq!(
                db.query_row("SELECT value FROM original", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                42
            );
        }
    }

    #[tokio::test]
    async fn pinned_memory_snapshot_does_not_block_history_or_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = Database::open(dir.path()).unwrap();
        let (ready, started) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let reader = db.clone();
        let snapshot = tokio::spawn(async move {
            reader
                .memory
                .read(move |conn| {
                    let tx = conn.unchecked_transaction()?;
                    let count = || {
                        tx.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, u64>(0))
                    };
                    assert_eq!(count()?, 0);
                    ready.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5))?;
                    Ok(count()?)
                })
                .await
        });
        started.await.unwrap();
        db.write(|conn| {
            conn.execute(
                "INSERT INTO sessions(id,meta,seq) VALUES('sample',x'',7)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let cursor = tokio::time::timeout(Duration::from_secs(2), db.cursor("sample".into())).await;
        release.send(()).unwrap();
        assert_eq!(cursor.unwrap().unwrap(), 7);
        assert_eq!(snapshot.await.unwrap().unwrap(), 0);
        db.shutdown().await.unwrap();
    }

    #[test]
    fn unversioned_database_never_gets_partial_forge_tables() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("forge.db")).unwrap();
        db.execute_batch("CREATE TABLE model_preferences(original);")
            .unwrap();
        assert!(Database::open(dir.path()).is_err());
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='sessions'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
}
