//! SQLite storage: same file format as the Swift app (`Storage/AppDatabase.swift`).
//! No schema changes beyond v48; the Rust side only reads and writes the shared schema.

pub mod repo;
pub mod schema;

use rusqlite::Connection;
use serde::Serialize;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum StorageError {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    Invalid(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Sql(error) => write!(f, "ошибка SQLite: {error}"),
            StorageError::Io(error) => write!(f, "ошибка файловой системы: {error}"),
            StorageError::Invalid(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        StorageError::Sql(error)
    }
}

impl From<std::io::Error> for StorageError {
    fn from(error: std::io::Error) -> Self {
        StorageError::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, StorageError>;

/// Real data folder, or the test profile override used by the Swift build too.
pub fn data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("HARNESS_DATA_DIR")
        && !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
        }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("HARNES_S_DATA")
}

pub fn database_path() -> PathBuf {
    data_dir().join("database").join("harness.db")
}

pub struct Storage {
    pub conn: Connection,
    pub path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct StorageStatus {
    pub data_dir: String,
    pub database_path: String,
    pub exists: bool,
    pub schema_version: Option<i64>,
    pub tables: i64,
}

impl Storage {
    /// Opens (and creates/migrates) the database at the real data path.
    pub fn open_default() -> Result<Self> {
        Self::open(database_path())
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        configure(&conn, true)?;
        let mut storage = Storage {
            conn,
            path: Some(path.to_path_buf()),
        };
        schema::migrate(&mut storage.conn)?;
        set_private_permissions(path);
        Ok(storage)
    }

    /// Second connection to an already-initialized file database. WAL and
    /// busy_timeout allow this connection to work while another agent turn or
    /// the scheduler uses its own connection.
    pub fn open_secondary(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let conn = Connection::open(path)?;
        configure_secondary(&conn)?;
        Ok(Storage {
            conn,
            path: Some(path.to_path_buf()),
        })
    }

    /// In-memory database for unit tests; same migrations as a file database.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        configure(&conn, false)?;
        let mut storage = Storage { conn, path: None };
        schema::migrate(&mut storage.conn)?;
        Ok(storage)
    }

    pub fn status(&self) -> Result<StorageStatus> {
        let path = database_path();
        let exists = path.exists();
        let tables: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )?;
        let schema_version: Option<i64> = if exists || self.path.is_some() {
            Some(schema::SCHEMA_VERSION)
        } else {
            None
        };
        Ok(StorageStatus {
            data_dir: data_dir().to_string_lossy().into_owned(),
            database_path: path.to_string_lossy().into_owned(),
            exists,
            schema_version,
            tables,
        })
    }

    pub fn schema_snapshot(&self) -> Result<Vec<(String, String, String, String)>> {
        Ok(schema::schema_snapshot(&self.conn)?)
    }
}

fn configure(conn: &Connection, file_backed: bool) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    if file_backed {
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    }
    Ok(())
}

fn configure_secondary(conn: &Connection) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
    Ok(())
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) {}

pub fn now_epoch_seconds() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub fn iso8601_from_epoch(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs / 3_600;
    let minute = (secs % 3_600) / 60;
    let second = secs % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub fn now_iso8601() -> String {
    iso8601_from_epoch(now_epoch_seconds())
}

/// Parses the ISO8601 forms Swift accepts (`...Z`, fractional seconds, offsets).
pub fn parse_iso8601(text: &str) -> Option<i64> {
    let raw = text.trim();
    let (date, rest) = raw.split_once('T').or_else(|| raw.split_once(' '))?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (time_part, offset_seconds) = if let Some(time) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        (time, 0i64)
    } else {
        let split_at = rest.rfind(['+', '-'])?;
        let (time, offset) = rest.split_at(split_at);
        let sign = if offset.starts_with('-') { -1i64 } else { 1i64 };
        let offset = &offset[1..];
        let (hours, minutes) = offset.split_once(':')?;
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        (time, sign * (hours * 3_600 + minutes * 60))
    };
    let mut time_parts = time_part.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let seconds_text = time_parts.next()?;
    let second_text = seconds_text.split('.').next()?;
    let second: i64 = second_text.parse().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days → civil date conversion, no extra crate.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
