//! The saved-edit store: one SQLite file beside `settings.json`.
//!
//! SQLite rather than anything with a server, because the only thing stored
//! here is cut lists - a few kilobytes each, written by one person, read back
//! by title. A service would mean a port, credentials, a memory footprint and
//! another thing to start in the LXC, in exchange for nothing this workload
//! asks for. `rusqlite`'s bundled feature compiles SQLite into the binary, so
//! the runtime image needs no package at all and a backup is one file copy.
//!
//! ⚠ **The file must live on local disk, never on the share.** SQLite takes
//! locks the way POSIX expects, and SMB/CIFS does not honour them reliably; a
//! database opened over a share can be corrupted by nothing more dramatic than
//! two writes landing together. `config/` is already a host bind mount, which
//! gives the same survive-a-rebuild property the old files had on the share.
//!
//! The cost of that, named rather than hidden: cut lists **no longer travel
//! with the library**. They used to sit beside the films, so moving the media
//! to another machine moved the cuts with it. Now they move with `config/`.
//!
//! The one-time import from those per-file cut lists lived here until
//! 2026-11-25; it had run, and the folder it read is no longer referenced by
//! anything. Restoring this database means copying the file back, not
//! re-reading the share.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use rusqlite::Connection;
use serde::Serialize;

use crate::{export::Job, ApiError};

/// Bumped when the schema changes; `migrate` applies everything above the
/// file's current `user_version`. Stored in the database itself rather than in
/// a table, which is what `user_version` is for.
const SCHEMA_VERSION: i64 = 2;

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    /// Kept so a snapshot can be written beside the live file - the same
    /// directory, so the rename-free copy never crosses a filesystem.
    path: PathBuf,
}

/// Beside `settings.json`, for the same reason the log file is: that directory
/// is the one already bind-mounted to survive a rebuild.
pub fn db_path(config_path: &Path) -> PathBuf {
    std::env::var("VEDITOR_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            config_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("edits.db")
        })
}

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let have: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if have >= SCHEMA_VERSION {
        return Ok(());
    }
    if have < 1 {
        conn.execute_batch(
            // Keyed by TITLE, exactly as the files were. That is a deliberate
            // behaviour, not an artefact of how they were stored: the same film
            // turns up at more than one path, and cuts you can only load from
            // the path they were saved at are cuts you cannot find when you
            // need them. A primary key on it also makes a save a plain upsert,
            // which is what removes the old scheme's "twin file" problem
            // outright rather than cleaning up after it.
            //
            // Segments are one JSON array rather than a child table. They are
            // always read and written whole, nothing queries inside them, and a
            // row per segment would buy ordering bugs and nothing else.
            "CREATE TABLE IF NOT EXISTS edits (
                 title        TEXT    PRIMARY KEY,
                 source       TEXT    NOT NULL,
                 source_size  INTEGER NOT NULL DEFAULT 0,
                 source_mtime INTEGER NOT NULL DEFAULT 0,
                 duration     REAL    NOT NULL DEFAULT 0,
                 fps          REAL    NOT NULL DEFAULT 0,
                 segments     TEXT    NOT NULL,
                 saved_at     INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS edits_saved_at ON edits (saved_at DESC);
             -- Key/value side table. Nothing reads it any more: it held the
             -- marker recording the one-time import of per-file cut lists,
             -- removed 2026-11-25 once that import had run. Kept as the
             -- record it is, and because dropping it would mean a migration
             -- that buys nothing.
             CREATE TABLE IF NOT EXISTS meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;
    }
    if have < 2 {
        // Job history. Added 2026-12-05 with the per-job log: jobs used to
        // live only in memory, so a restart lost every record and left `.part`
        // files behind with nothing saying whose they were.
        //
        // `outputs` and `snapped` are JSON text for the same reason cut-list
        // segments are: always read and written whole, never queried inside.
        // `parts` is the list of unfinished `.part` files this job has open -
        // the one thing startup recovery is allowed to delete.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                 id            TEXT    PRIMARY KEY,
                 seq           INTEGER NOT NULL DEFAULT 0,
                 source        TEXT    NOT NULL DEFAULT '',
                 mode          TEXT    NOT NULL DEFAULT '',
                 status        TEXT    NOT NULL,
                 progress      REAL    NOT NULL DEFAULT 0,
                 message       TEXT    NOT NULL DEFAULT '',
                 outputs       TEXT    NOT NULL DEFAULT '[]',
                 started_at    INTEGER NOT NULL DEFAULT 0,
                 finished_at   INTEGER NOT NULL DEFAULT 0,
                 total_seconds REAL    NOT NULL DEFAULT 0,
                 snapped       TEXT    NOT NULL DEFAULT '[]',
                 verified      INTEGER NOT NULL DEFAULT 0,
                 parts         TEXT    NOT NULL DEFAULT '[]'
             );
             CREATE INDEX IF NOT EXISTS jobs_started ON jobs (started_at DESC, seq DESC);
             CREATE TABLE IF NOT EXISTS job_log (
                 id     INTEGER PRIMARY KEY AUTOINCREMENT,
                 job_id TEXT    NOT NULL,
                 ts     INTEGER NOT NULL,
                 level  TEXT    NOT NULL,
                 msg    TEXT    NOT NULL
             );
             CREATE INDEX IF NOT EXISTS job_log_job ON job_log (job_id, id);",
        )?;
    }
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

// ---------------------------------------------------------------- job history

/// Finished jobs kept, newest first. Bounded by count AND age: count alone
/// keeps a year-old failure alive on a quiet box, age alone lets a batch of
/// thousands grow the file.
pub const JOB_HISTORY_MAX: i64 = 500;
pub const JOB_HISTORY_DAYS: u64 = 90;
/// Lines kept per job. A frame-exact export writes a dozen; the ceiling is for
/// a loop gone wrong, not for normal use.
pub const JOB_LOG_LINES_MAX: i64 = 500;
/// Longest single log line, in characters.
pub const JOB_LOG_LINE_CHARS: usize = 400;

pub fn is_unfinished(status: &str) -> bool {
    status == "queued" || status == "running"
}

#[derive(Clone, Debug, Serialize)]
pub struct LogLine {
    pub ts: u64,
    pub level: String,
    pub msg: String,
}

const JOB_COLS: &str = "id, seq, source, mode, status, progress, message, outputs, \
                        started_at, finished_at, total_seconds, snapped, verified, parts";

fn job_from_row(r: &rusqlite::Row) -> rusqlite::Result<Job> {
    let json = |i: usize| -> rusqlite::Result<String> { r.get(i) };
    Ok(Job {
        id: r.get(0)?,
        seq: r.get::<_, i64>(1)?.max(0) as u64,
        source: r.get(2)?,
        mode: r.get(3)?,
        status: r.get(4)?,
        progress: r.get(5)?,
        message: r.get(6)?,
        outputs: serde_json::from_str(&json(7)?).unwrap_or_default(),
        started_at: r.get::<_, i64>(8)?.max(0) as u64,
        finished_at: r.get::<_, i64>(9)?.max(0) as u64,
        total_seconds: r.get(10)?,
        snapped: serde_json::from_str(&json(11)?).unwrap_or_default(),
        verified: r.get::<_, i64>(12)? != 0,
        parts: serde_json::from_str(&json(13)?).unwrap_or_default(),
    })
}

/// Insert or update one job's row.
pub fn job_save(c: &Connection, j: &Job) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO jobs (id, seq, source, mode, status, progress, message, outputs,
                           started_at, finished_at, total_seconds, snapped, verified, parts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(id) DO UPDATE SET
             seq = ?2, source = ?3, mode = ?4, status = ?5, progress = ?6,
             message = ?7, outputs = ?8, started_at = ?9, finished_at = ?10,
             total_seconds = ?11, snapped = ?12, verified = ?13, parts = ?14",
        rusqlite::params![
            j.id,
            j.seq as i64,
            j.source,
            j.mode,
            j.status,
            j.progress,
            j.message,
            serde_json::to_string(&j.outputs).unwrap_or_else(|_| "[]".into()),
            j.started_at as i64,
            j.finished_at as i64,
            j.total_seconds,
            serde_json::to_string(&j.snapped).unwrap_or_else(|_| "[]".into()),
            j.verified as i64,
            serde_json::to_string(&j.parts).unwrap_or_else(|_| "[]".into()),
        ],
    )
    .map(|_| ())
}

pub fn job_get(c: &Connection, id: &str) -> rusqlite::Result<Option<Job>> {
    let sql = format!("SELECT {JOB_COLS} FROM jobs WHERE id = ?1");
    match c.query_row(&sql, [id], job_from_row) {
        Ok(j) => Ok(Some(j)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Finished jobs, newest first.
pub fn jobs_finished(c: &Connection, limit: i64) -> rusqlite::Result<Vec<Job>> {
    let sql = format!(
        "SELECT {JOB_COLS} FROM jobs WHERE status NOT IN ('queued', 'running')
         ORDER BY started_at DESC, seq DESC LIMIT ?1"
    );
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map([limit], job_from_row)?;
    rows.collect()
}

/// Appends lines to one job's log, up to `JOB_LOG_LINES_MAX`. Lines are
/// clipped, and the caller is responsible for them carrying no file names.
pub fn job_log_add(
    c: &Connection,
    id: &str,
    ts: u64,
    level: &str,
    lines: &[String],
) -> rusqlite::Result<()> {
    let have: i64 = c.query_row(
        "SELECT COUNT(*) FROM job_log WHERE job_id = ?1",
        [id],
        |r| r.get(0),
    )?;
    let room = (JOB_LOG_LINES_MAX - have).max(0) as usize;
    for l in lines.iter().take(room) {
        let msg: String = l.chars().take(JOB_LOG_LINE_CHARS).collect();
        c.execute(
            "INSERT INTO job_log (job_id, ts, level, msg) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, ts as i64, level, msg],
        )?;
    }
    Ok(())
}

pub fn job_log_list(c: &Connection, id: &str) -> rusqlite::Result<Vec<LogLine>> {
    let mut st = c.prepare("SELECT ts, level, msg FROM job_log WHERE job_id = ?1 ORDER BY id")?;
    let rows = st.query_map([id], |r| {
        Ok(LogLine {
            ts: r.get::<_, i64>(0)?.max(0) as u64,
            level: r.get(1)?,
            msg: r.get(2)?,
        })
    })?;
    rows.collect()
}

/// Drops finished jobs past the age or count bound, and their log lines.
/// Unfinished jobs are never pruned.
pub fn jobs_prune(c: &Connection, now: u64) -> rusqlite::Result<()> {
    let cutoff = now.saturating_sub(JOB_HISTORY_DAYS * 86_400) as i64;
    c.execute(
        "DELETE FROM jobs WHERE status NOT IN ('queued', 'running')
           AND finished_at > 0 AND finished_at < ?1",
        [cutoff],
    )?;
    c.execute(
        "DELETE FROM jobs WHERE status NOT IN ('queued', 'running')
           AND id NOT IN (SELECT id FROM jobs ORDER BY started_at DESC, seq DESC LIMIT ?1)",
        [JOB_HISTORY_MAX],
    )?;
    c.execute(
        "DELETE FROM job_log WHERE job_id NOT IN (SELECT id FROM jobs)",
        [],
    )?;
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    pub jobs: usize,
    pub parts_removed: usize,
}

/// Startup recovery: every job still `queued` or `running` was cut off by the
/// process stopping. Marks it `interrupted` and removes the `.part` files it
/// had open - and only those, as recorded in its own row. Anything else in the
/// output folder is the user's.
///
/// Runs before the server listens, so no job of this process can exist yet and
/// nothing here can delete a file a live job is writing.
pub fn jobs_recover(c: &Connection, now: u64) -> rusqlite::Result<Recovered> {
    let sql = format!("SELECT {JOB_COLS} FROM jobs WHERE status IN ('queued', 'running')");
    let stale: Vec<Job> = {
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map([], job_from_row)?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut out = Recovered::default();
    for mut j in stale {
        let was = j.status.clone();
        let mut removed = 0usize;
        let mut kept = 0usize;
        for p in &j.parts {
            // Belt and braces: the row is trusted, but a delete is only ever
            // issued for something named like the partial file it claims to be.
            if !p.ends_with(".part") {
                continue;
            }
            match std::fs::remove_file(p) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => kept += 1,
            }
        }
        j.status = "interrupted".into();
        j.message = "interrupted - the server stopped while this job was unfinished".into();
        j.finished_at = now;
        j.parts.clear();
        job_save(c, &j)?;

        let mut lines = vec![format!(
            "interrupted: the server stopped while this job was {was}"
        )];
        if removed > 0 {
            lines.push(format!("removed {removed} unfinished output file(s)"));
        }
        if kept > 0 {
            lines.push(format!("could not remove {kept} unfinished output file(s)"));
        }
        job_log_add(c, &j.id, now, "warn", &lines)?;
        out.jobs += 1;
        out.parts_removed += removed;
    }
    Ok(out)
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Db> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        // WAL so a read never blocks behind the autosave's write, and NORMAL
        // because losing the last few milliseconds of an autosave to a power
        // cut is not worth an fsync on every keystroke. busy_timeout covers the
        // one case a single process can still contend with itself: a blocking
        // task mid-write while another starts.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&conn)?;
        Ok(Db {
            conn: Arc::new(Mutex::new(conn)),
            path: path.to_path_buf(),
        })
    }

    /// Runs one piece of database work off the async runtime.
    ///
    /// `rusqlite` is synchronous, and these queries are small enough that
    /// blocking inline would usually be harmless - but "usually" is how an
    /// executor ends up stalled behind a `.part` file on a sleeping NAS. The
    /// lock is taken inside the blocking closure, so it is never held across an
    /// await point.
    pub async fn call<T, F>(&self, f: F) -> Result<T, ApiError>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| ApiError::Internal("the saved-edit store is poisoned".into()))?;
            f(&guard).map_err(|e| ApiError::Internal(format!("saved-edit store: {e}")))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("saved-edit store task failed: {e}")))?
    }

    /// A consistent copy of the whole database, as bytes.
    ///
    /// `VACUUM INTO` rather than reading `edits.db` off disk, because in WAL
    /// mode the live file is only half the story - the recent writes are in
    /// `edits.db-wal`, so a plain file copy can hand back a database missing
    /// the last cut list saved. `VACUUM INTO` writes one self-contained,
    /// already-compacted file from a single read transaction.
    ///
    /// The snapshot is written beside the database, read, and deleted. It is
    /// small - a few hundred KB for hundreds of cut lists - so holding it in
    /// memory to serve is cheaper than streaming a file that then has to be
    /// cleaned up if the client disconnects mid-download.
    pub async fn snapshot(&self) -> Result<Vec<u8>, ApiError> {
        let tmp = self.path.with_file_name(format!(
            "{}.snapshot-{}.db",
            self.path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "edits.db".into()),
            std::process::id()
        ));
        // VACUUM INTO refuses to write over an existing file, so a snapshot
        // left behind by a killed process would block every later download.
        let _ = tokio::fs::remove_file(&tmp).await;

        let target = tmp.to_string_lossy().to_string();
        self.call(move |c| c.execute("VACUUM INTO ?1", [&target]).map(|_| ()))
            .await?;

        let bytes = tokio::fs::read(&tmp)
            .await
            .map_err(|e| ApiError::Internal(format!("snapshot could not be read back: {e}")));
        let _ = tokio::fs::remove_file(&tmp).await;
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory unique to one test, removed by the caller.
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("veditor-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        c
    }

    fn job(id: &str, status: &str, started: u64) -> Job {
        let mut j = Job::new_for_test(id, status);
        j.started_at = started;
        j.finished_at = if db_unfinished(status) {
            0
        } else {
            started + 5
        };
        j
    }

    fn db_unfinished(s: &str) -> bool {
        is_unfinished(s)
    }

    #[test]
    fn v1_database_upgrades_to_v2_and_keeps_its_cut_lists() {
        // V-11 Upgrade: a file written by the previous release.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE edits (title TEXT PRIMARY KEY, source TEXT NOT NULL,
                 source_size INTEGER NOT NULL DEFAULT 0, source_mtime INTEGER NOT NULL DEFAULT 0,
                 duration REAL NOT NULL DEFAULT 0, fps REAL NOT NULL DEFAULT 0,
                 segments TEXT NOT NULL, saved_at INTEGER NOT NULL DEFAULT 0);
             INSERT INTO edits (title, source, segments) VALUES ('keep me', 'a.mp4', '[]');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        migrate(&c).unwrap();
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 2);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM edits", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        c.execute("SELECT COUNT(*) FROM jobs", []).ok();
        job_save(&c, &job("x", "done", 10)).unwrap();
        // Running it again is a no-op.
        migrate(&c).unwrap();
        assert!(job_get(&c, "x").unwrap().is_some());
    }

    #[test]
    fn job_row_round_trips_including_outputs_and_snaps() {
        let c = mem();
        let mut j = job("a-1", "done", 100);
        j.outputs = vec!["/out/x_cut.mp4".into()];
        j.verified = true;
        j.parts = vec!["/out/y.mp4.part".into()];
        j.snapped = vec![crate::export::SnapNote {
            requested_start: 1.0,
            requested_end: 2.0,
            actual_start: 1.5,
            actual_end: 2.5,
        }];
        job_save(&c, &j).unwrap();
        let back = job_get(&c, "a-1").unwrap().unwrap();
        assert_eq!(back.outputs, j.outputs);
        assert!(back.verified);
        assert_eq!(back.parts, j.parts);
        assert_eq!(back.snapped.len(), 1);
        assert!(job_get(&c, "nope").unwrap().is_none());
    }

    #[test]
    fn log_keeps_order_clips_long_lines_and_stops_at_the_cap() {
        let c = mem();
        job_save(&c, &job("a", "running", 1)).unwrap();
        job_log_add(&c, "a", 1, "info", &["first".into(), "second".into()]).unwrap();
        job_log_add(&c, "a", 2, "error", &["x".repeat(JOB_LOG_LINE_CHARS + 50)]).unwrap();
        let lines = job_log_list(&c, "a").unwrap();
        assert_eq!(lines[0].msg, "first");
        assert_eq!(lines[1].msg, "second");
        assert_eq!(lines[2].msg.chars().count(), JOB_LOG_LINE_CHARS);
        assert_eq!(lines[2].level, "error");

        let many: Vec<String> = (0..JOB_LOG_LINES_MAX + 20).map(|i| i.to_string()).collect();
        job_log_add(&c, "a", 3, "info", &many).unwrap();
        assert_eq!(
            job_log_list(&c, "a").unwrap().len() as i64,
            JOB_LOG_LINES_MAX
        );
        // Another job is unaffected by the first one being full.
        job_log_add(&c, "b", 3, "info", &["hi".into()]).unwrap();
        assert_eq!(job_log_list(&c, "b").unwrap().len(), 1);
    }

    #[test]
    fn prune_drops_old_and_excess_finished_jobs_but_never_unfinished_ones() {
        let c = mem();
        let now = 1_000_000_000u64;
        let day = 86_400u64;
        // Older than the age bound.
        let mut old = job("old", "failed", now - (JOB_HISTORY_DAYS + 1) * day);
        old.finished_at = old.started_at + 1;
        job_save(&c, &old).unwrap();
        job_log_add(&c, "old", 1, "info", &["gone with its job".into()]).unwrap();
        // An unfinished job from long ago must survive (recovery handles it).
        job_save(&c, &job("stuck", "running", now - 200 * day)).unwrap();
        // More than the count bound, all recent.
        for i in 0..(JOB_HISTORY_MAX + 10) as u64 {
            job_save(&c, &job(&format!("j{i}"), "done", now - 1000 + i)).unwrap();
        }
        jobs_prune(&c, now).unwrap();
        assert!(job_get(&c, "old").unwrap().is_none());
        assert!(job_log_list(&c, "old").unwrap().is_empty());
        assert!(job_get(&c, "stuck").unwrap().is_some());
        let kept: i64 = c
            .query_row("SELECT COUNT(*) FROM jobs WHERE status = 'done'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(kept <= JOB_HISTORY_MAX, "kept {kept}");
        // The newest survive, the oldest of the recent ones do not.
        let newest = format!("j{}", JOB_HISTORY_MAX + 9);
        assert!(job_get(&c, &newest).unwrap().is_some());
        assert!(job_get(&c, "j0").unwrap().is_none());
    }

    #[test]
    fn recovery_marks_interrupted_and_removes_only_the_recorded_part_file() {
        // V-06 Restart / V-16 Long-running work.
        let dir = scratch("recover");
        let mine = dir.join("clip_cut.mp4.part");
        let theirs = dir.join("someone_elses.mp4.part");
        let finished = dir.join("done.mp4");
        let not_a_part = dir.join("precious.mp4");
        for f in [&mine, &theirs, &finished, &not_a_part] {
            std::fs::write(f, b"x").unwrap();
        }
        let c = mem();
        let mut running = job("r", "running", 10);
        running.parts = vec![
            mine.to_string_lossy().into(),
            not_a_part.to_string_lossy().into(),
        ];
        job_save(&c, &running).unwrap();
        job_save(&c, &job("q", "queued", 11)).unwrap();
        let mut done = job("d", "done", 5);
        done.outputs = vec![finished.to_string_lossy().into()];
        job_save(&c, &done).unwrap();

        let r = jobs_recover(&c, 99).unwrap();
        assert_eq!(
            r,
            Recovered {
                jobs: 2,
                parts_removed: 1
            }
        );
        assert!(!mine.exists(), "the recorded .part must go");
        assert!(theirs.exists(), "a .part nobody recorded must stay");
        assert!(finished.exists(), "finished output must stay");
        assert!(
            not_a_part.exists(),
            "only paths ending .part are ever deleted"
        );

        for id in ["r", "q"] {
            let j = job_get(&c, id).unwrap().unwrap();
            assert_eq!(j.status, "interrupted");
            assert_eq!(j.finished_at, 99);
            assert!(j.parts.is_empty());
        }
        assert_eq!(job_get(&c, "d").unwrap().unwrap().status, "done");
        let log = job_log_list(&c, "r").unwrap();
        assert!(log.iter().any(|l| l.msg.starts_with("interrupted")));
        assert!(log.iter().all(|l| !l.msg.contains(&*dir.to_string_lossy())));

        // Idempotent: a second start finds nothing to do.
        assert_eq!(jobs_recover(&c, 100).unwrap(), Recovered::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_copes_with_a_part_file_already_gone() {
        let c = mem();
        let mut j = job("r", "running", 10);
        j.parts = vec!["/definitely/not/there.mp4.part".into()];
        job_save(&c, &j).unwrap();
        let r = jobs_recover(&c, 99).unwrap();
        assert_eq!(
            r,
            Recovered {
                jobs: 1,
                parts_removed: 0
            }
        );
    }

    #[test]
    fn finished_listing_is_newest_first_and_leaves_unfinished_out() {
        let c = mem();
        job_save(&c, &job("a", "done", 1)).unwrap();
        job_save(&c, &job("b", "failed", 3)).unwrap();
        job_save(&c, &job("c", "running", 4)).unwrap();
        job_save(&c, &job("d", "interrupted", 2)).unwrap();
        let ids: Vec<String> = jobs_finished(&c, 10)
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(ids, ["b", "d", "a"]);
        assert_eq!(jobs_finished(&c, 1).unwrap().len(), 1);
        assert!(jobs_finished(&c, 0).unwrap().is_empty());
    }
}
