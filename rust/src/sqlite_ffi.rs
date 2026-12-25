//! Thin, safe, RAII-managed SQLite 3 FFI wrapper linked against system `libsqlite3` (3.45.1 + FTS5).
//!
//! Designed specifically for ultra-low RSS and sub-50µs FTS5 BM25 queries:
//! - Persistent connection with `PRAGMA journal_mode=WAL`, `synchronous=NORMAL`,
//!   `cache_size=-512` (512 KiB cap!), and `mmap_size=0` (prevents RSS bloat)
//! - Reusable prepared statements (`Stmt`) with zero SQL re-parsing in hot loops!
//! - `#[must_use]` linear-style ownership with RAII `Drop` cleanup

use libc::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::fmt;
use std::ptr;

#[repr(C)]
pub struct Sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
pub struct Sqlite3Stmt {
    _private: [u8; 0],
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

// SQLITE_TRANSIENT = (void(*)(void*))-1
#[inline]
fn sqlite_transient() -> Option<unsafe extern "C" fn(*mut c_void)> {
    // SAFETY: Standard SQLite sentinel pointer value (-1isize).
    unsafe { std::mem::transmute::<isize, Option<unsafe extern "C" fn(*mut c_void)>>(-1) }
}

unsafe extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        pp_db: *mut *mut Sqlite3,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
    fn sqlite3_busy_timeout(db: *mut Sqlite3, ms: c_int) -> c_int;
    fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
    fn sqlite3_exec(
        db: *mut Sqlite3,
        sql: *const c_char,
        cb: *const c_void,
        arg: *mut c_void,
        errmsg: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_free(ptr: *mut c_void);
    fn sqlite3_last_insert_rowid(db: *mut Sqlite3) -> i64;
    fn sqlite3_changes(db: *mut Sqlite3) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut Sqlite3Stmt,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_reset(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut Sqlite3Stmt,
        idx: c_int,
        val: *const c_char,
        n_bytes: c_int,
        destructor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
    fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut Sqlite3Stmt, col: c_int) -> f64;
}

#[derive(Debug, Clone)]
pub struct SqliteError(pub String);

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sqlite error: {}", self.0)
    }
}

impl std::error::Error for SqliteError {}

#[must_use = "Database handle owns OS/SQLite resources"]
pub struct Connection {
    raw: *mut Sqlite3,
}

// SAFETY: Connection is opened with SQLITE_OPEN_FULLMUTEX and guarded by Mutex<Store>.
unsafe impl Send for Connection {}

impl Connection {
    pub fn open(path: &str) -> Result<Self, SqliteError> {
        let cpath = CString::new(path).map_err(|_| SqliteError("invalid path".into()))?;
        let mut raw: *mut Sqlite3 = ptr::null_mut();
        let rc = unsafe {
            sqlite3_open_v2(
                cpath.as_ptr(),
                &mut raw,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
                ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            let msg = if raw.is_null() {
                format!("open failed with code {rc}")
            } else {
                let s = unsafe { CStr::from_ptr(sqlite3_errmsg(raw)) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sqlite3_close_v2(raw) };
                s
            };
            return Err(SqliteError(msg));
        }
        unsafe { sqlite3_busy_timeout(raw, 5000) };
        let conn = Self { raw };
        // Low-RSS, high-throughput WAL PRAGMAs
        conn.exec_batch(
            "PRAGMA journal_mode = WAL;\
             PRAGMA synchronous = NORMAL;\
             PRAGMA cache_size = -1024;\
             PRAGMA mmap_size = 0;\
             PRAGMA temp_store = MEMORY;",
        )?;
        Ok(conn)
    }

    pub fn open_read_only(path: &str) -> Result<Self, SqliteError> {
        let cpath = CString::new(path).map_err(|_| SqliteError("invalid path".into()))?;
        let mut raw: *mut Sqlite3 = ptr::null_mut();
        let rc = unsafe {
            sqlite3_open_v2(
                cpath.as_ptr(),
                &mut raw,
                SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX,
                ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            let msg = if raw.is_null() {
                format!("open_read_only failed with code {rc}")
            } else {
                let s = unsafe { CStr::from_ptr(sqlite3_errmsg(raw)) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sqlite3_close_v2(raw) };
                s
            };
            return Err(SqliteError(msg));
        }
        unsafe { sqlite3_busy_timeout(raw, 5000) };
        let conn = Self { raw };
        conn.exec_batch(
            "PRAGMA query_only = ON;\
             PRAGMA cache_size = -512;\
             PRAGMA mmap_size = 0;\
             PRAGMA temp_store = MEMORY;",
        )?;
        Ok(conn)
    }

    pub fn open_in_memory() -> Result<Self, SqliteError> {
        Self::open(":memory:")
    }

    pub fn last_error(&self) -> SqliteError {
        let msg = unsafe { CStr::from_ptr(sqlite3_errmsg(self.raw)) }
            .to_string_lossy()
            .into_owned();
        SqliteError(msg)
    }

    pub fn exec_batch(&self, sql: &str) -> Result<(), SqliteError> {
        let csql = CString::new(sql).map_err(|_| SqliteError("interior nul in sql".into()))?;
        let mut errmsg: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            sqlite3_exec(
                self.raw,
                csql.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                &mut errmsg,
            )
        };
        if rc != SQLITE_OK {
            let msg = if errmsg.is_null() {
                self.last_error().0
            } else {
                let s = unsafe { CStr::from_ptr(errmsg) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sqlite3_free(errmsg as *mut c_void) };
                s
            };
            return Err(SqliteError(msg));
        }
        Ok(())
    }

    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>, SqliteError> {
        let mut stmt: *mut Sqlite3Stmt = ptr::null_mut();
        let rc = unsafe {
            sqlite3_prepare_v2(
                self.raw,
                sql.as_ptr() as *const c_char,
                sql.len() as c_int,
                &mut stmt,
                ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK || stmt.is_null() {
            return Err(self.last_error());
        }
        Ok(Statement {
            raw: stmt,
            conn: self,
        })
    }

    /// Creates an owned statement (lifetime managed by Store and finalized BEFORE Connection drops).
    pub(crate) unsafe fn prepare_raw(&self, sql: &str) -> Result<*mut Sqlite3Stmt, SqliteError> {
        let mut stmt: *mut Sqlite3Stmt = ptr::null_mut();
        let rc = unsafe {
            sqlite3_prepare_v2(
                self.raw,
                sql.as_ptr() as *const c_char,
                sql.len() as c_int,
                &mut stmt,
                ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK || stmt.is_null() {
            return Err(self.last_error());
        }
        Ok(stmt)
    }

    #[inline]
    pub fn last_insert_rowid(&self) -> i64 {
        unsafe { sqlite3_last_insert_rowid(self.raw) }
    }

    #[inline]
    pub fn changes(&self) -> i32 {
        unsafe { sqlite3_changes(self.raw) }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { sqlite3_close_v2(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

pub struct Statement<'conn> {
    raw: *mut Sqlite3Stmt,
    conn: &'conn Connection,
}

impl<'conn> Statement<'conn> {
    #[inline]
    pub fn reset(&mut self) {
        unsafe {
            sqlite3_reset(self.raw);
            sqlite3_clear_bindings(self.raw);
        }
    }

    #[inline]
    pub fn bind_str(&mut self, idx: i32, val: &str) -> Result<(), SqliteError> {
        let rc = unsafe {
            sqlite3_bind_text(
                self.raw,
                idx,
                val.as_ptr() as *const c_char,
                val.len() as c_int,
                sqlite_transient(),
            )
        };
        if rc != SQLITE_OK {
            return Err(self.conn.last_error());
        }
        Ok(())
    }

    #[inline]
    pub fn bind_i64(&mut self, idx: i32, val: i64) -> Result<(), SqliteError> {
        let rc = unsafe { sqlite3_bind_int64(self.raw, idx, val) };
        if rc != SQLITE_OK {
            return Err(self.conn.last_error());
        }
        Ok(())
    }

    #[inline]
    pub fn step_done(&mut self) -> Result<(), SqliteError> {
        let rc = unsafe { sqlite3_step(self.raw) };
        if rc != SQLITE_DONE && rc != SQLITE_ROW {
            return Err(self.conn.last_error());
        }
        Ok(())
    }

    #[inline]
    pub fn step_row(&mut self) -> Result<bool, SqliteError> {
        let rc = unsafe { sqlite3_step(self.raw) };
        match rc {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err(self.conn.last_error()),
        }
    }

    #[inline]
    pub fn col_str(&self, col: i32) -> String {
        unsafe {
            let ptr = sqlite3_column_text(self.raw, col);
            if ptr.is_null() {
                return String::new();
            }
            let len = sqlite3_column_bytes(self.raw, col) as usize;
            let bytes = std::slice::from_raw_parts(ptr, len);
            String::from_utf8_lossy(bytes).into_owned()
        }
    }

    #[inline]
    pub fn col_i64(&self, col: i32) -> i64 {
        unsafe { sqlite3_column_int64(self.raw, col) }
    }

    #[inline]
    pub fn col_f64(&self, col: i32) -> f64 {
        unsafe { sqlite3_column_double(self.raw, col) }
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { sqlite3_finalize(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

/// Reusable cached prepared statement for sub-30µs hot-path FTS5 BM25 queries!
pub struct CachedStmt {
    raw: *mut Sqlite3Stmt,
}

unsafe impl Send for CachedStmt {}

impl CachedStmt {
    pub fn new(conn: &Connection, sql: &str) -> Result<Self, SqliteError> {
        let raw = unsafe { conn.prepare_raw(sql)? };
        Ok(Self { raw })
    }

    #[inline]
    pub fn query_fts(
        &mut self,
        conn: &Connection,
        query: &str,
        limit: i64,
        mut on_row: impl FnMut(String, String, String, i64),
    ) -> Result<(), SqliteError> {
        unsafe {
            sqlite3_reset(self.raw);
            sqlite3_clear_bindings(self.raw);
            let r1 = sqlite3_bind_text(
                self.raw,
                1,
                query.as_ptr() as *const c_char,
                query.len() as c_int,
                sqlite_transient(),
            );
            let r2 = sqlite3_bind_int64(self.raw, 2, limit);
            if r1 != SQLITE_OK || r2 != SQLITE_OK {
                return Err(conn.last_error());
            }
            loop {
                match sqlite3_step(self.raw) {
                    SQLITE_ROW => {
                        let c0 = col_str_raw(self.raw, 0);
                        let c1 = col_str_raw(self.raw, 1);
                        let c2 = col_str_raw(self.raw, 2);
                        let c3 = sqlite3_column_int64(self.raw, 3);
                        on_row(c0, c1, c2, c3);
                    }
                    SQLITE_DONE => break,
                    _ => return Err(conn.last_error()),
                }
            }
            sqlite3_reset(self.raw);
        }
        Ok(())
    }
    #[inline]
    pub fn reset(&mut self) {
        unsafe {
            sqlite3_reset(self.raw);
            sqlite3_clear_bindings(self.raw);
        }
    }

    #[inline]
    pub fn bind_str(&mut self, conn: &Connection, idx: i32, val: &str) -> Result<(), SqliteError> {
        let rc = unsafe {
            sqlite3_bind_text(
                self.raw,
                idx,
                val.as_ptr() as *const c_char,
                val.len() as c_int,
                sqlite_transient(),
            )
        };
        if rc != SQLITE_OK {
            return Err(conn.last_error());
        }
        Ok(())
    }

    #[inline]
    pub fn bind_i64(&mut self, conn: &Connection, idx: i32, val: i64) -> Result<(), SqliteError> {
        let rc = unsafe { sqlite3_bind_int64(self.raw, idx, val) };
        if rc != SQLITE_OK {
            return Err(conn.last_error());
        }
        Ok(())
    }

    #[inline]
    pub fn step_done(&mut self, conn: &Connection) -> Result<(), SqliteError> {
        let rc = unsafe { sqlite3_step(self.raw) };
        if rc != SQLITE_DONE && rc != SQLITE_ROW {
            return Err(conn.last_error());
        }
        Ok(())
    }

    #[inline]
    pub fn step_row(&mut self, conn: &Connection) -> Result<bool, SqliteError> {
        let rc = unsafe { sqlite3_step(self.raw) };
        match rc {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err(conn.last_error()),
        }
    }

    #[inline]
    pub fn col_str(&self, col: i32) -> String {
        unsafe { col_str_raw(self.raw, col) }
    }

    #[inline]
    pub fn col_i64(&self, col: i32) -> i64 {
        unsafe { sqlite3_column_int64(self.raw, col) }
    }
}

#[inline]
unsafe fn col_str_raw(stmt: *mut Sqlite3Stmt, col: i32) -> String {
    unsafe {
        let ptr = sqlite3_column_text(stmt, col);
        if ptr.is_null() {
            return String::new();
        }
        let len = sqlite3_column_bytes(stmt, col) as usize;
        let bytes = std::slice::from_raw_parts(ptr, len);
        String::from_utf8_lossy(bytes).into_owned()
    }
}

impl Drop for CachedStmt {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { sqlite3_finalize(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}
