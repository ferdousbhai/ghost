//! Rebuildable, owner-only (`0600`) local SQLite FTS5 sidecar index for archived
//! conversation sessions (`$GHOST_HOME/archive/.search.sqlite`).
//!
//! Privacy & safety invariants:
//! - Indexes ONLY immutable archived `.jsonl` sessions inside `archive_dir` — NEVER scans
//!   or indexes `Documents/Notes/` or any other directory.
//! - Stored as a derived sidecar (`0600` inside `0700` `archive_dir`) using the system's
//!   `libsqlite3` directly (zero extra Cargo crates).
//! - Automatically rebuilt from `archive_dir/*.jsonl` if missing, outdated, or corrupt.
//! - Updated incrementally on archive creation/deletion and completely deleted on purge.
use crate::conversation_log::{
    LogEntry, SessionSummary, TranscriptBucket, TranscriptHit, archive_session_path, ascii_stem, entry_searchable_messages, is_valid_session_id,
    match_snippet, matches_date_window, matches_role_filter, message_count, parse_query_clauses, read_log_file, score_clause, summarize_session,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const INDEX_FILENAME: &str = ".search.sqlite";
const SCHEMA_VERSION: i64 = 1;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;
const SQLITE_NULL: c_int = 5;
const SQLITE_TRANSIENT: isize = -1;

#[repr(C)]
struct Sqlite3 {
    _opaque: [u8; 0],
}

#[repr(C)]
struct Sqlite3Stmt {
    _opaque: [u8; 0],
}

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(filename: *const c_char, pp_db: *mut *mut Sqlite3, flags: c_int, z_vfs: *const c_char) -> c_int;
    fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
    fn sqlite3_exec(db: *mut Sqlite3, sql: *const c_char, callback: *const c_void, arg: *mut c_void, errmsg: *mut *mut c_char) -> c_int;
    fn sqlite3_free(ptr: *mut c_void);
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut Sqlite3Stmt,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_reset(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_bind_text(stmt: *mut Sqlite3Stmt, idx: c_int, val: *const c_char, n: c_int, destructor: isize) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
    fn sqlite3_bind_null(stmt: *mut Sqlite3Stmt, idx: c_int) -> c_int;
    fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
    fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
    fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
}

fn index_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(crate) fn index_path(archive_dir: &Path) -> PathBuf {
    archive_dir.join(INDEX_FILENAME)
}

fn remove_index_files(archive_dir: &Path) {
    let base = index_path(archive_dir);
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let path = if suffix.is_empty() { base.clone() } else { PathBuf::from(format!("{}{suffix}", base.display())) };
        let _ = std::fs::remove_file(path);
    }
}

struct Db {
    raw: *mut Sqlite3,
}

impl Drop for Db {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was opened by `sqlite3_open_v2` and is owned solely by `Db`.
            unsafe {
                sqlite3_close_v2(self.raw);
            }
        }
    }
}

struct Stmt<'a> {
    db: &'a Db,
    raw: *mut Sqlite3Stmt,
}

impl Drop for Stmt<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was prepared by `sqlite3_prepare_v2` and is finalized once here.
            unsafe {
                sqlite3_finalize(self.raw);
            }
        }
    }
}

impl Db {
    fn open_private(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            crate::private_file::ensure_private_dir(parent)?;
        }
        // Pre-create with mode 0600 (refusing symlinks) and tighten any pre-existing file so SQLite never exposes a world-readable index.
        let _ = std::fs::OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        let c_path = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "archive index path contains NUL"))?;
        let mut raw: *mut Sqlite3 = std::ptr::null_mut();
        // SAFETY: `c_path` is a valid NUL-terminated path; `raw` receives the handle on success or error.
        let rc = unsafe {
            sqlite3_open_v2(c_path.as_ptr(), &raw mut raw, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX, std::ptr::null())
        };
        if rc != SQLITE_OK || raw.is_null() {
            let msg = if raw.is_null() {
                format!("sqlite3_open_v2 failed ({rc})")
            } else {
                // SAFETY: `raw` is a valid sqlite3 handle returned by `sqlite3_open_v2`.
                let err = unsafe { CStr::from_ptr(sqlite3_errmsg(raw)).to_string_lossy().into_owned() };
                unsafe { sqlite3_close_v2(raw) };
                err
            };
            return Err(io::Error::other(msg));
        }
        let db = Self { raw };
        db.exec("PRAGMA journal_mode = DELETE; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;")?;
        Ok(db)
    }

    fn open_readonly(path: &Path) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "sqlite path is not a regular file"));
        }
        let c_path =
            CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sqlite path contains NUL"))?;
        let mut raw: *mut Sqlite3 = std::ptr::null_mut();
        // SAFETY: `c_path` is a valid NUL-terminated path; `raw` receives the handle on success or error.
        let rc = unsafe { sqlite3_open_v2(c_path.as_ptr(), &raw mut raw, SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX, std::ptr::null()) };
        if rc != SQLITE_OK || raw.is_null() {
            let msg = if raw.is_null() {
                format!("sqlite3_open_v2 failed ({rc})")
            } else {
                // SAFETY: `raw` is a valid sqlite3 handle returned by `sqlite3_open_v2`.
                let err = unsafe { CStr::from_ptr(sqlite3_errmsg(raw)).to_string_lossy().into_owned() };
                unsafe { sqlite3_close_v2(raw) };
                err
            };
            return Err(io::Error::other(msg));
        }
        let db = Self { raw };
        let _ = db.exec("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;");
        Ok(db)
    }

    fn last_error(&self, context: &str) -> io::Error {
        // SAFETY: `self.raw` is a live sqlite3 handle.
        let msg = unsafe { CStr::from_ptr(sqlite3_errmsg(self.raw)).to_string_lossy().into_owned() };
        io::Error::other(format!("{context}: {msg}"))
    }

    fn exec(&self, sql: &str) -> io::Result<()> {
        let c_sql = CString::new(sql).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SQL contains NUL"))?;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        // SAFETY: `self.raw` and `c_sql` are valid; `err_ptr` is freed via `sqlite3_free` if non-null.
        let rc = unsafe { sqlite3_exec(self.raw, c_sql.as_ptr(), std::ptr::null(), std::ptr::null_mut(), &raw mut err_ptr) };
        if rc != SQLITE_OK {
            let msg = if err_ptr.is_null() {
                self.last_error("sqlite3_exec").to_string()
            } else {
                // SAFETY: `err_ptr` was allocated by SQLite and is NUL-terminated.
                let s = unsafe { CStr::from_ptr(err_ptr).to_string_lossy().into_owned() };
                unsafe { sqlite3_free(err_ptr.cast()) };
                s
            };
            return Err(io::Error::other(msg));
        }
        Ok(())
    }

    fn prepare(&self, sql: &str) -> io::Result<Stmt<'_>> {
        let mut raw: *mut Sqlite3Stmt = std::ptr::null_mut();
        let len = c_int::try_from(sql.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SQL too large"))?;
        // SAFETY: `sql` bytes are valid for `len` bytes and `self.raw` is a live sqlite3 handle.
        let rc = unsafe { sqlite3_prepare_v2(self.raw, sql.as_ptr().cast(), len, &raw mut raw, std::ptr::null_mut()) };
        if rc != SQLITE_OK || raw.is_null() {
            return Err(self.last_error("sqlite3_prepare_v2"));
        }
        Ok(Stmt { db: self, raw })
    }

    fn init_schema(&self) -> io::Result<()> {
        self.exec(
            "CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                bytes INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                created_at TEXT,
                updated_at TEXT,
                message_count INTEGER NOT NULL,
                preview TEXT
            );
            CREATE TABLE IF NOT EXISTS messages (
                rowid INTEGER PRIMARY KEY,
                session_id TEXT NOT NULL,
                msg_offset INTEGER NOT NULL,
                entry_id TEXT NOT NULL,
                at TEXT NOT NULL,
                role TEXT NOT NULL,
                is_command INTEGER NOT NULL,
                lane TEXT NOT NULL,
                prompt_preview TEXT,
                body TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id);
            CREATE INDEX IF NOT EXISTS idx_messages_filters ON messages(session_id, lane, at);
            CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                body,
                content='messages',
                content_rowid='rowid',
                tokenize='porter unicode61'
            );
            CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, body) VALUES ('delete', old.rowid, old.body);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, body) VALUES ('delete', old.rowid, old.body);
                INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
            END;
            PRAGMA user_version = 1;",
        )
    }

    fn verify_healthy(&self) -> io::Result<bool> {
        let mut version = self.prepare("PRAGMA user_version;")?;
        let ver = if version.step()? { version.col_i64(0) } else { 0 };
        if ver != SCHEMA_VERSION {
            return Ok(false);
        }
        let mut check = self.prepare("PRAGMA quick_check(1);")?;
        if !check.step()? || check.col_text(0) != "ok" {
            return Ok(false);
        }
        let mut probe = self.prepare("SELECT count(*) FROM sessions WHERE 0;")?;
        let _ = probe.step()?;
        let mut fts = self.prepare("SELECT count(*) FROM messages_fts WHERE 0;")?;
        let _ = fts.step()?;
        Ok(true)
    }
}

impl Stmt<'_> {
    fn reset(&mut self) {
        // SAFETY: `self.raw` is a live prepared statement.
        unsafe {
            sqlite3_reset(self.raw);
            sqlite3_clear_bindings(self.raw);
        }
    }

    fn bind_text(&mut self, idx: c_int, value: &str) -> io::Result<()> {
        let len = c_int::try_from(value.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "text too large"))?;
        // SAFETY: `value` bytes are valid for `len`; `SQLITE_TRANSIENT` copies immediately inside SQLite.
        let rc = unsafe { sqlite3_bind_text(self.raw, idx, value.as_ptr().cast(), len, SQLITE_TRANSIENT) };
        if rc != SQLITE_OK {
            return Err(self.db.last_error("sqlite3_bind_text"));
        }
        Ok(())
    }

    fn bind_opt_text(&mut self, idx: c_int, value: Option<&str>) -> io::Result<()> {
        match value {
            Some(text) => self.bind_text(idx, text),
            None => {
                // SAFETY: `self.raw` is a live prepared statement.
                let rc = unsafe { sqlite3_bind_null(self.raw, idx) };
                if rc != SQLITE_OK { Err(self.db.last_error("sqlite3_bind_null")) } else { Ok(()) }
            }
        }
    }

    fn bind_i64(&mut self, idx: c_int, value: i64) -> io::Result<()> {
        // SAFETY: `self.raw` is a live prepared statement.
        let rc = unsafe { sqlite3_bind_int64(self.raw, idx, value) };
        if rc != SQLITE_OK { Err(self.db.last_error("sqlite3_bind_int64")) } else { Ok(()) }
    }

    /// Advance the statement: `Ok(true)` for a row, `Ok(false)` when done.
    fn step(&mut self) -> io::Result<bool> {
        // SAFETY: `self.raw` is a live prepared statement.
        match unsafe { sqlite3_step(self.raw) } {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err(self.db.last_error("sqlite3_step")),
        }
    }

    fn col_i64(&self, col: c_int) -> i64 {
        // SAFETY: caller calls only after `step()` returned `Ok(true)`.
        unsafe { sqlite3_column_int64(self.raw, col) }
    }

    fn col_text(&self, col: c_int) -> String {
        // SAFETY: caller calls only after `step()` returned `Ok(true)`.
        unsafe {
            let ptr = sqlite3_column_text(self.raw, col);
            if ptr.is_null() {
                return String::new();
            }
            let len = sqlite3_column_bytes(self.raw, col).max(0) as usize;
            let bytes = std::slice::from_raw_parts(ptr, len);
            String::from_utf8_lossy(bytes).into_owned()
        }
    }

    fn col_opt_text(&self, col: c_int) -> Option<String> {
        // SAFETY: caller calls only after `step()` returned `Ok(true)`.
        unsafe {
            if sqlite3_column_type(self.raw, col) == SQLITE_NULL {
                return None;
            }
        }
        Some(self.col_text(col))
    }
}

/// Read the first text column of `sql` from an existing SQLite database in read-only mode.
pub(crate) fn query_readonly_text_column(path: &Path, sql: &str) -> io::Result<Vec<String>> {
    let db = Db::open_readonly(path)?;
    let mut stmt = db.prepare(sql)?;
    let mut rows = Vec::new();
    while stmt.step()? {
        rows.push(stmt.col_text(0));
    }
    Ok(rows)
}

/// Inspect column names of `table` in an existing SQLite database in read-only mode.
/// Returns an empty list when `table` does not exist.
pub(crate) fn sqlite_table_columns(path: &Path, table: &str) -> io::Result<Vec<String>> {
    if table.is_empty() || !table.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid sqlite table identifier"));
    }
    let db = Db::open_readonly(path)?;
    let mut stmt = db.prepare(&format!("PRAGMA table_info({table});"))?;
    let mut cols = Vec::new();
    while stmt.step()? {
        let name = stmt.col_text(1);
        if !name.is_empty() {
            cols.push(name);
        }
    }
    Ok(cols)
}

/// Read `col_count` columns from `sql` on an existing SQLite database in read-only mode.
pub(crate) fn query_readonly_rows(path: &Path, sql: &str, col_count: usize) -> io::Result<Vec<Vec<Option<String>>>> {
    let db = Db::open_readonly(path)?;
    let mut stmt = db.prepare(sql)?;
    let mut rows = Vec::new();
    while stmt.step()? {
        let mut row = Vec::with_capacity(col_count);
        for idx in 0..col_count {
            row.push(stmt.col_opt_text(idx as c_int));
        }
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
pub(crate) fn write_test_sqlite(path: &Path, sql: &str) -> io::Result<()> {
    let db = Db::open_private(path)?;
    db.exec(sql)
}

/// Scan `archive_dir` for valid `<id>.jsonl` session files and their `(bytes, mtime_ns)`.
fn disk_archive_files(archive_dir: &Path) -> io::Result<HashMap<String, (u64, i64)>> {
    let dir = match std::fs::read_dir(archive_dir) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(err) => return Err(err),
    };
    let mut files = HashMap::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
        let Some(id) = name.strip_suffix(".jsonl") else { continue };
        if !is_valid_session_id(id) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
        files.insert(id.to_string(), (meta.len(), mtime_ns));
    }
    Ok(files)
}

fn open_or_rebuild_db(archive_dir: &Path) -> io::Result<Db> {
    let path = index_path(archive_dir);
    let existed = path.exists();
    if existed
        && let Ok(db) = Db::open_private(&path)
        && db.verify_healthy().unwrap_or(false)
    {
        return Ok(db);
    }
    if existed {
        remove_index_files(archive_dir);
    }
    let db = Db::open_private(&path)?;
    db.init_schema()?;
    Ok(db)
}

fn candidate_preview_for(entry: &LogEntry) -> Option<String> {
    match entry {
        LogEntry::User { text, origin: None, .. } => crate::conversation_log::prompt_title_for_index(text),
        LogEntry::Command { command, excluded: false, .. } => crate::conversation_log::first_line_for_index(&format!("!{command}")),
        _ => None,
    }
}

fn index_session_into_db(db: &Db, archive_dir: &Path, id: &str, bytes: u64, mtime_ns: i64) -> io::Result<()> {
    let path = archive_session_path(archive_dir, id);
    let entries = read_log_file(&path)?.unwrap_or_default();
    let summary = summarize_session(id.to_string(), false, &entries, bytes);

    let mut del_msgs = db.prepare("DELETE FROM messages WHERE session_id = ?1;")?;
    del_msgs.bind_text(1, id)?;
    let _ = del_msgs.step()?;

    let mut upsert_session = db.prepare(
        "INSERT OR REPLACE INTO sessions (session_id, bytes, mtime_ns, created_at, updated_at, message_count, preview)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
    )?;
    upsert_session.bind_text(1, id)?;
    upsert_session.bind_i64(2, bytes as i64)?;
    upsert_session.bind_i64(3, mtime_ns)?;
    upsert_session.bind_opt_text(4, summary.created_at.as_deref())?;
    upsert_session.bind_opt_text(5, summary.updated_at.as_deref())?;
    upsert_session.bind_i64(6, summary.message_count as i64)?;
    upsert_session.bind_opt_text(7, summary.preview.as_deref())?;
    let _ = upsert_session.step()?;

    let mut ins_msg = db.prepare(
        "INSERT INTO messages (session_id, msg_offset, entry_id, at, role, is_command, lane, prompt_preview, body)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
    )?;
    let mut session_offset = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        let count = message_count(entry);
        let first = session_offset;
        session_offset += count;
        if count == 0 {
            continue;
        }
        let at = entry.at().unwrap_or_default();
        let lane = entry.lane_id();
        let preview = candidate_preview_for(entry);
        let entry_id_base = format!("e{index}");
        for (rel, (entry_id, role, is_command, body)) in entry_searchable_messages(entry, &entry_id_base).into_iter().enumerate() {
            ins_msg.reset();
            ins_msg.bind_text(1, id)?;
            ins_msg.bind_i64(2, (first + rel) as i64)?;
            ins_msg.bind_text(3, &entry_id)?;
            ins_msg.bind_text(4, at)?;
            ins_msg.bind_text(5, role)?;
            ins_msg.bind_i64(6, i64::from(is_command))?;
            ins_msg.bind_text(7, lane)?;
            ins_msg.bind_opt_text(8, (rel == 0).then_some(preview.as_deref()).flatten())?;
            ins_msg.bind_text(9, &body)?;
            let _ = ins_msg.step()?;
        }
    }
    Ok(())
}

/// Synchronize `archive_dir/.search.sqlite` against all immutable `archive_dir/*.jsonl` files.
/// Returns `Ok(None)` when no archived sessions exist (ensuring any stale sidecar is removed).
fn open_synced(archive_dir: &Path) -> io::Result<Option<Db>> {
    let disk = disk_archive_files(archive_dir)?;
    if disk.is_empty() {
        remove_index_files(archive_dir);
        return Ok(None);
    }
    let sync_once = || -> io::Result<Db> {
        let db = open_or_rebuild_db(archive_dir)?;
        let mut existing: HashMap<String, (u64, i64)> = HashMap::new();
        {
            let mut stmt = db.prepare("SELECT session_id, bytes, mtime_ns FROM sessions;")?;
            while stmt.step()? {
                existing.insert(stmt.col_text(0), (stmt.col_i64(1).max(0) as u64, stmt.col_i64(2)));
            }
        }
        let stale: Vec<String> = existing.keys().filter(|id| !disk.contains_key(*id)).cloned().collect();
        let dirty: Vec<(String, u64, i64)> =
            disk.iter().filter(|(id, stamp)| existing.get(*id) != Some(*stamp)).map(|(id, (b, m))| (id.clone(), *b, *m)).collect();
        if stale.is_empty() && dirty.is_empty() {
            return Ok(db);
        }
        db.exec("BEGIN IMMEDIATE;")?;
        let update = (|| -> io::Result<()> {
            if !stale.is_empty() {
                let mut del_msgs = db.prepare("DELETE FROM messages WHERE session_id = ?1;")?;
                let mut del_sess = db.prepare("DELETE FROM sessions WHERE session_id = ?1;")?;
                for id in &stale {
                    del_msgs.reset();
                    del_msgs.bind_text(1, id)?;
                    let _ = del_msgs.step()?;
                    del_sess.reset();
                    del_sess.bind_text(1, id)?;
                    let _ = del_sess.step()?;
                }
            }
            for (id, bytes, mtime_ns) in &dirty {
                index_session_into_db(&db, archive_dir, id, *bytes, *mtime_ns)?;
            }
            Ok(())
        })();
        match update {
            Ok(()) => {
                db.exec("COMMIT;")?;
                Ok(db)
            }
            Err(err) => {
                let _ = db.exec("ROLLBACK;");
                Err(err)
            }
        }
    };
    match sync_once() {
        Ok(db) => Ok(Some(db)),
        Err(_) => {
            // Corrupt or mismatched sidecar mid-sync: wipe and rebuild cleanly once.
            remove_index_files(archive_dir);
            sync_once().map(Some)
        }
    }
}

/// Best-effort sync after creating a new archived session file so subsequent searches are instant.
pub(crate) fn on_archive_created(archive_dir: &Path) {
    let _guard = index_lock().lock().unwrap();
    let _ = open_synced(archive_dir);
}

/// Remove a single deleted archived session from `.search.sqlite` (or delete the sidecar when empty).
pub(crate) fn on_archive_deleted(archive_dir: &Path, id: &str) {
    let _guard = index_lock().lock().unwrap();
    let path = index_path(archive_dir);
    if !path.exists() {
        return;
    }
    let removed = (|| -> io::Result<()> {
        let db = Db::open_private(&path)?;
        if !db.verify_healthy().unwrap_or(false) {
            return Err(io::Error::other("unhealthy archive index"));
        }
        db.exec("BEGIN IMMEDIATE;")?;
        let res = (|| -> io::Result<i64> {
            let mut del_msgs = db.prepare("DELETE FROM messages WHERE session_id = ?1;")?;
            del_msgs.bind_text(1, id)?;
            let _ = del_msgs.step()?;
            let mut del_sess = db.prepare("DELETE FROM sessions WHERE session_id = ?1;")?;
            del_sess.bind_text(1, id)?;
            let _ = del_sess.step()?;
            let mut count = db.prepare("SELECT count(*) FROM sessions;")?;
            Ok(if count.step()? { count.col_i64(0) } else { 0 })
        })();
        match res {
            Ok(remaining) => {
                db.exec("COMMIT;")?;
                drop(db);
                if remaining == 0 {
                    remove_index_files(archive_dir);
                }
                Ok(())
            }
            Err(err) => {
                let _ = db.exec("ROLLBACK;");
                Err(err)
            }
        }
    })();
    if removed.is_err() {
        remove_index_files(archive_dir);
    }
}

/// Completely delete `.search.sqlite` and any SQLite journal files (used on archive purge).
pub(crate) fn purge_index(archive_dir: &Path) {
    let _guard = index_lock().lock().unwrap();
    remove_index_files(archive_dir);
}

/// List archived sessions newest-first straight from `.search.sqlite` without re-reading `.jsonl` files.
pub(crate) fn list_sessions(archive_dir: &Path) -> io::Result<Vec<SessionSummary>> {
    let _guard = index_lock().lock().unwrap();
    let Some(db) = open_synced(archive_dir)? else {
        return Ok(Vec::new());
    };
    let mut stmt = db.prepare(
        "SELECT session_id, created_at, updated_at, message_count, preview, bytes
         FROM sessions
         ORDER BY COALESCE(updated_at, '') DESC, COALESCE(created_at, '') DESC, session_id DESC;",
    )?;
    let mut out = Vec::new();
    while stmt.step()? {
        out.push(SessionSummary {
            id: stmt.col_text(0),
            current: false,
            created_at: stmt.col_opt_text(1),
            updated_at: stmt.col_opt_text(2),
            message_count: stmt.col_i64(3).max(0) as usize,
            preview: stmt.col_opt_text(4),
            bytes: stmt.col_i64(5).max(0) as u64,
        });
    }
    Ok(out)
}

fn fts_tokens(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty()).map(str::to_lowercase).collect()
}

/// Build an FTS5 `MATCH` candidate union across all positive phrases/terms, or `None` when any clause
/// has no indexable alphanumeric token (e.g. empty query, pure `-exclude`, or pure punctuation).
fn build_fts_match(clauses: &[crate::conversation_log::QueryClause]) -> Option<String> {
    if clauses.is_empty() {
        return None;
    }
    let mut exprs: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |expr: String| {
        if seen.insert(expr.clone()) {
            exprs.push(expr);
        }
    };
    for clause in clauses {
        if clause.phrases.is_empty() && clause.terms.is_empty() {
            return None;
        }
        for phrase in &clause.phrases {
            let toks = fts_tokens(phrase);
            if toks.is_empty() {
                return None;
            }
            if toks.len() == 1 {
                push(format!("\"{}\"*", toks[0]));
            } else {
                push(format!("\"{}\"", toks.join(" ")));
            }
        }
        for term in &clause.terms {
            let toks = fts_tokens(term);
            if toks.is_empty() {
                return None;
            }
            if toks.len() == 1 {
                let word = &toks[0];
                push(format!("\"{word}\"*"));
                if let Some(stem) = ascii_stem(word)
                    && stem != word
                {
                    push(format!("\"{stem}\"*"));
                }
            } else {
                push(format!("\"{}\"", toks.join(" ")));
            }
        }
    }
    (!exprs.is_empty()).then(|| exprs.join(" OR "))
}

fn static_role(role: &str) -> &'static str {
    match role {
        "user" => "user",
        "assistant" => "assistant",
        "inbox" => "inbox",
        _ => "user",
    }
}

/// Search archived sessions via the FTS5 sidecar index, returning `(total_archived_messages, scored_hits)`.
/// Exact ranking, partial coverage, `-exclude`, phrase matching, and snippet centering reuse
/// `conversation_log`'s `score_clause` & `match_snippet` so results match unindexed scans 1:1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_archived(
    archive_dir: &Path,
    session_filter: Option<&str>,
    query: &str,
    lane: Option<&str>,
    role_filter: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> io::Result<(usize, Vec<TranscriptHit>)> {
    let _guard = index_lock().lock().unwrap();
    let Some(db) = open_synced(archive_dir)? else {
        return Ok((0, Vec::new()));
    };

    let total_messages = {
        let mut stmt = if let Some(sid) = session_filter {
            let mut s = db.prepare("SELECT COALESCE(SUM(message_count), 0) FROM sessions WHERE session_id = ?1;")?;
            s.bind_text(1, sid)?;
            s
        } else {
            db.prepare("SELECT COALESCE(SUM(message_count), 0) FROM sessions;")?
        };
        if stmt.step()? { stmt.col_i64(0).max(0) as usize } else { 0 }
    };

    let clauses = parse_query_clauses(query);
    let has_filter = lane.is_some() || role_filter.is_some() || since.is_some() || until.is_some();
    if clauses.is_empty() && !has_filter {
        return Ok((total_messages, Vec::new()));
    }

    let fts_match = build_fts_match(&clauses);
    let mut sql = if fts_match.is_some() {
        String::from(
            "SELECT m.session_id, m.msg_offset, m.entry_id, m.at, m.role, m.is_command, m.lane, m.body
             FROM messages_fts f
             JOIN messages m ON m.rowid = f.rowid
             WHERE messages_fts MATCH ?1",
        )
    } else {
        String::from("SELECT session_id, msg_offset, entry_id, at, role, is_command, lane, body FROM messages WHERE 1 = 1")
    };
    let mut binds: Vec<String> = Vec::new();
    if let Some(expr) = fts_match {
        binds.push(expr);
    }
    if let Some(sid) = session_filter {
        binds.push(sid.to_string());
        sql.push_str(&format!(" AND session_id = ?{}", binds.len()));
    }
    if let Some(wanted_lane) = lane {
        binds.push(wanted_lane.to_string());
        sql.push_str(&format!(" AND lane = ?{}", binds.len()));
    }
    match role_filter {
        Some("command") => sql.push_str(" AND is_command = 1"),
        Some(target) => {
            binds.push(target.to_string());
            sql.push_str(&format!(" AND is_command = 0 AND role = ?{}", binds.len()));
        }
        None => {}
    }
    if let Some(s) = since {
        binds.push(s.to_string());
        sql.push_str(&format!(" AND at != '' AND at >= ?{}", binds.len()));
    }
    if let Some(u) = until {
        binds.push(u.to_string());
        if u.len() == 10 {
            sql.push_str(&format!(" AND length(at) >= 10 AND substr(at, 1, 10) <= ?{}", binds.len()));
        } else {
            sql.push_str(&format!(" AND at != '' AND at <= ?{}", binds.len()));
        }
    }

    let mut stmt = db.prepare(&sql)?;
    for (idx, val) in binds.iter().enumerate() {
        stmt.bind_text((idx + 1) as c_int, val)?;
    }

    let mut hits = Vec::new();
    while stmt.step()? {
        let session_id = stmt.col_text(0);
        let msg_offset = stmt.col_i64(1).max(0) as usize;
        let entry_id = stmt.col_text(2);
        let at = stmt.col_text(3);
        let role = static_role(&stmt.col_text(4));
        let is_command = stmt.col_i64(5) != 0;
        let raw_lane = stmt.col_text(6);
        let body = stmt.col_text(7);

        if !matches_date_window(&at, since, until) || !matches_role_filter(role_filter, role, is_command) {
            continue;
        }
        let (score, needles) = if clauses.is_empty() {
            (1, Vec::new())
        } else {
            let lower = body.to_lowercase();
            let Some(best) = clauses.iter().filter_map(|c| score_clause(c, &lower, role)).max_by_key(|(s, _)| *s) else {
                continue;
            };
            best
        };
        let entry_lane = (!crate::lanes::is_primary(&raw_lane)).then_some(raw_lane);
        hits.push(TranscriptHit::new(Some(session_id), msg_offset, entry_id, at, role, entry_lane, match_snippet(&body, &needles, 180), score));
    }
    Ok((total_messages, hits))
}

/// Build `(session, YYYY-MM-DD, lane)` timeline buckets for archived sessions directly from `.search.sqlite`.
pub(crate) fn index_archived(
    archive_dir: &Path,
    session_filter: Option<&str>,
    lane: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> io::Result<(usize, Vec<TranscriptBucket>)> {
    let _guard = index_lock().lock().unwrap();
    let Some(db) = open_synced(archive_dir)? else {
        return Ok((0, Vec::new()));
    };
    let total_messages = {
        let mut stmt = if let Some(sid) = session_filter {
            let mut s = db.prepare("SELECT COALESCE(SUM(message_count), 0) FROM sessions WHERE session_id = ?1;")?;
            s.bind_text(1, sid)?;
            s
        } else {
            db.prepare("SELECT COALESCE(SUM(message_count), 0) FROM sessions;")?
        };
        if stmt.step()? { stmt.col_i64(0).max(0) as usize } else { 0 }
    };

    let mut sql = String::from("SELECT session_id, msg_offset, at, lane, prompt_preview FROM messages WHERE 1 = 1");
    let mut binds: Vec<String> = Vec::new();
    if let Some(sid) = session_filter {
        binds.push(sid.to_string());
        sql.push_str(&format!(" AND session_id = ?{}", binds.len()));
    }
    if let Some(wanted_lane) = lane {
        binds.push(wanted_lane.to_string());
        sql.push_str(&format!(" AND lane = ?{}", binds.len()));
    }
    if let Some(s) = since {
        binds.push(s.to_string());
        sql.push_str(&format!(" AND at != '' AND at >= ?{}", binds.len()));
    }
    if let Some(u) = until {
        binds.push(u.to_string());
        if u.len() == 10 {
            sql.push_str(&format!(" AND length(at) >= 10 AND substr(at, 1, 10) <= ?{}", binds.len()));
        } else {
            sql.push_str(&format!(" AND at != '' AND at <= ?{}", binds.len()));
        }
    }
    sql.push_str(" ORDER BY session_id, msg_offset;");

    let mut stmt = db.prepare(&sql)?;
    for (idx, val) in binds.iter().enumerate() {
        stmt.bind_text((idx + 1) as c_int, val)?;
    }

    let mut map: BTreeMap<(Option<String>, String, Option<String>), TranscriptBucket> = BTreeMap::new();
    while stmt.step()? {
        let session_id = stmt.col_text(0);
        let msg_offset = stmt.col_i64(1).max(0) as usize;
        let at = stmt.col_text(2);
        let raw_lane = stmt.col_text(3);
        let preview = stmt.col_opt_text(4);
        if !matches_date_window(&at, since, until) {
            continue;
        }
        let day = at.get(..10).filter(|d| d.len() == 10).unwrap_or("undated").to_string();
        let entry_lane = (!crate::lanes::is_primary(&raw_lane)).then_some(raw_lane);
        let key = (Some(session_id.clone()), day.clone(), entry_lane.clone());
        map.entry(key)
            .and_modify(|b| {
                b.messages += 1;
                b.last_offset = msg_offset;
                if !at.is_empty() {
                    if b.first_at.is_empty() {
                        b.first_at = at.clone();
                    }
                    b.last_at = at.clone();
                }
                if b.preview.is_empty()
                    && let Some(p) = &preview
                {
                    b.preview = p.clone();
                }
            })
            .or_insert_with(|| TranscriptBucket {
                session: Some(session_id),
                date: day,
                lane: entry_lane,
                messages: 1,
                first_offset: msg_offset,
                last_offset: msg_offset,
                first_at: at.clone(),
                last_at: at,
                preview: preview.unwrap_or_default(),
            });
    }
    Ok((total_messages, map.into_values().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_log::{
        AssistantPart, Origin, append_log, archive_log_file, delete_all_archived_sessions, delete_archived_session, list_archived_sessions,
        new_conversation_entry,
    };
    use serde_json::json;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("ghost-archive-idx-{}", crate::random::uuid()));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fts5_sidecar_is_0600_rebuilds_when_missing_or_corrupt_never_indexes_notes_and_deletes_on_purge() {
        let scratch = Scratch::new();
        let conv = scratch.0.join("conversation");
        let archive = scratch.0.join("archive");
        let notes = scratch.0.join("Documents/Notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("Secret.md"), "topsecret-notes-only-token").unwrap();

        let entries = [
            new_conversation_entry(1_765_000_000_000),
            LogEntry::User { at: "2026-03-03T10:00:00Z".into(), text: "Finally moved into the Lisbon flat.".into(), origin: None, lane: None },
            LogEntry::Assistant {
                at: "2026-03-03T10:01:00Z".into(),
                content: vec![
                    AssistantPart::ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: json!({ "command": "cat invoice.txt" }),
                        failed: false,
                        output: Some("INV-99 final invoice paid".into()),
                    },
                    AssistantPart::text("Noted your Lisbon apartment move."),
                ],
                error: None,
                lane: Some("l2".into()),
            },
            LogEntry::User {
                at: "2026-03-04T09:00:00Z".into(),
                text: "Draft invoice for client Acme.".into(),
                origin: Some(Origin::Inbox),
                lane: None,
            },
        ];
        append_log(&conv, &entries).unwrap();
        let id = archive_log_file(&conv, &archive, 1_765_000_000_000).unwrap().expect("archived");

        let db_file = index_path(&archive);
        assert!(db_file.exists(), "sidecar index should exist after archive");
        assert_eq!(std::fs::metadata(&db_file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&archive).unwrap().permissions().mode() & 0o777, 0o700);

        // Search queries support phrases, OR, -exclude, stemming, partial coverage, lane, role, date bounds.
        let (total, lisbon) = search_archived(&archive, None, "Lisbon apartment move", None, None, None, None).unwrap();
        assert_eq!(total, 3);
        assert_eq!(lisbon.len(), 2);

        let (_, no_draft) = search_archived(&archive, None, "invoice -draft", None, None, None, None).unwrap();
        assert_eq!(no_draft.len(), 1);
        assert_eq!(no_draft[0].entry_id, "e2");

        let (_, or_hits) = search_archived(&archive, None, "flat OR \"INV-99\"", None, None, None, None).unwrap();
        assert_eq!(or_hits.len(), 2);

        let (_, l2_hits) = search_archived(&archive, Some(&id), "Lisbon", Some("l2"), None, None, None).unwrap();
        assert_eq!(l2_hits.len(), 1);
        assert_eq!(l2_hits[0].lane.as_deref(), Some("l2"));

        // Documents/Notes is NEVER indexed.
        let (_, note_hits) = search_archived(&archive, None, "topsecret-notes-only-token", None, None, None, None).unwrap();
        assert!(note_hits.is_empty());

        // Corrupting the sidecar triggers automatic transparent rebuild with mode 0600.
        std::fs::write(&db_file, b"not a valid sqlite database header!!!").unwrap();
        let listed = list_archived_sessions(&archive).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(std::fs::metadata(&db_file).unwrap().permissions().mode() & 0o777, 0o600);
        let (_, rebuilt) = search_archived(&archive, None, "\"INV-99\"", None, None, None, None).unwrap();
        assert_eq!(rebuilt.len(), 1);

        // Deleting the sidecar rebuilds automatically on next query.
        std::fs::remove_file(&db_file).unwrap();
        assert!(!db_file.exists());
        let (_, recreated) = search_archived(&archive, None, "Lisbon", None, None, None, None).unwrap();
        assert_eq!(recreated.len(), 2);
        assert!(db_file.exists());

        // Single delete removes rows and deletes sidecar once archive is empty.
        assert!(delete_archived_session(&archive, &id).unwrap());
        assert!(!db_file.exists(), "sidecar should be deleted when last archive is removed");

        // Re-archive then purge all removes sidecar cleanly.
        let _ = archive_log_file(&conv, &archive, 1_765_000_000_000).unwrap().expect("re-archived");
        assert!(db_file.exists());
        assert_eq!(delete_all_archived_sessions(&archive).unwrap(), 1);
        assert!(!db_file.exists(), "sidecar must be deleted on archive purge");
    }
}
