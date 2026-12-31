//! What a TokenSave index occupies on disk, and how two indexes differ.
//!
//! Everything here reads a copy, so a measurement never changes the index.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use libsql::Connection;
use libsql::Value;
use serde::Serialize;
use tempfile::TempDir;

/// Pages of one table or index.
#[derive(Debug, Clone, Copy, Serialize)]
pub(super) struct ObjectSize {
    pub(super) bytes: u64,
    /// Bytes of these pages that hold nothing.
    pub(super) unused: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Footprint {
    /// Size of the database file.
    pub(super) file_bytes: u64,
    /// Size of the write-ahead log.
    pub(super) wal_bytes: u64,
    pub(super) page_size: u64,
    /// Pages after the write-ahead log is applied.
    pub(super) page_count: u64,
    pub(super) free_pages: u64,
    pub(super) objects: BTreeMap<String, ObjectSize>,
    pub(super) rows: BTreeMap<String, u64>,
}

/// Symbols and edges that only one of two indexes holds.
#[derive(Debug, Clone, Copy, Serialize)]
pub(super) struct GraphDifference {
    pub(super) nodes_only_synced: u64,
    pub(super) nodes_only_fresh: u64,
    pub(super) edges_only_synced: u64,
    pub(super) edges_only_fresh: u64,
}

struct Snapshot {
    connection: Connection,
    path: PathBuf,
    _database: libsql::Database,
    _directory: TempDir,
}

fn log_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

fn file_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

fn failed(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

async fn snapshot(source: &Path) -> Result<Snapshot, String> {
    let directory = tempfile::tempdir().map_err(|e| failed(source, e))?;
    let path = directory.path().join("db");
    std::fs::copy(source, &path).map_err(|e| failed(source, e))?;
    let log = log_path(source);
    if log.exists() {
        std::fs::copy(&log, log_path(&path)).map_err(|e| failed(&log, e))?;
    }
    let database = libsql::Builder::new_local(&path)
        .build()
        .await
        .map_err(|e| failed(source, e))?;
    let connection = database.connect().map_err(|e| failed(source, e))?;
    Ok(Snapshot {
        connection,
        path,
        _database: database,
        _directory: directory,
    })
}

/// Values of every row. They are copied while the statement is on the row,
/// because a `libsql::Row` reads from the statement.
async fn rows(connection: &Connection, sql: &str) -> Result<Vec<Vec<Value>>, String> {
    let failed = |e: libsql::Error| format!("{sql}: {e}");
    let mut found = connection.query(sql, ()).await.map_err(failed)?;
    let columns = found.column_count();
    let mut rows = Vec::new();
    while let Some(row) = found.next().await.map_err(failed)? {
        let mut values = Vec::new();
        for column in 0..columns {
            values.push(row.get_value(column).map_err(failed)?);
        }
        rows.push(values);
    }
    Ok(rows)
}

fn text(row: &[Value], column: usize) -> Result<String, String> {
    match row.get(column) {
        Some(Value::Text(text)) => Ok(text.clone()),
        other => Err(format!("expected text, found {other:?}")),
    }
}

fn number(row: &[Value], column: usize) -> Result<u64, String> {
    match row.get(column) {
        Some(Value::Integer(value)) => u64::try_from(*value).map_err(|e| e.to_string()),
        other => Err(format!("expected a number, found {other:?}")),
    }
}

async fn scalar(connection: &Connection, sql: &str) -> Result<u64, String> {
    let found = rows(connection, sql).await?;
    let row = found.first().ok_or_else(|| format!("{sql}: no row"))?;
    number(row, 0)
}

/// Moves the write-ahead log into the database file.
async fn apply_log(connection: &Connection) -> Result<(), String> {
    rows(connection, "PRAGMA wal_checkpoint(TRUNCATE)").await?;
    Ok(())
}

pub(super) async fn footprint(path: &Path) -> Result<Footprint, String> {
    let file = file_bytes(path);
    let log = file_bytes(&log_path(path));
    let copy = snapshot(path).await?;
    let connection = &copy.connection;
    apply_log(connection).await?;

    let mut objects = BTreeMap::new();
    let pages = "SELECT name, SUM(pgsize), SUM(unused) FROM dbstat GROUP BY name";
    for row in rows(connection, pages).await? {
        let size = ObjectSize {
            bytes: number(&row, 1)?,
            unused: number(&row, 2)?,
        };
        objects.insert(text(&row, 0)?, size);
    }
    let mut counts = BTreeMap::new();
    let tables = "SELECT name FROM sqlite_master
                  WHERE type = 'table' AND sql NOT LIKE 'CREATE VIRTUAL%'";
    for row in rows(connection, tables).await? {
        let name = text(&row, 0)?;
        let count = scalar(connection, &format!("SELECT count(*) FROM \"{name}\"")).await?;
        counts.insert(name, count);
    }

    Ok(Footprint {
        file_bytes: file,
        wal_bytes: log,
        page_size: scalar(connection, "PRAGMA page_size").await?,
        page_count: scalar(connection, "PRAGMA page_count").await?,
        free_pages: scalar(connection, "PRAGMA freelist_count").await?,
        objects,
        rows: counts,
    })
}

/// Size of the database after `VACUUM`, optionally after merging the segments
/// of every full-text table.
pub(super) async fn compacted_bytes(path: &Path, merge_full_text: bool) -> Result<u64, String> {
    let copy = snapshot(path).await?;
    let connection = &copy.connection;
    if merge_full_text {
        let tables = "SELECT name FROM sqlite_master
                      WHERE sql LIKE 'CREATE VIRTUAL TABLE%fts5%'";
        for row in rows(connection, tables).await? {
            let name = text(&row, 0)?;
            let merge = format!("INSERT INTO \"{name}\"(\"{name}\") VALUES('optimize')");
            rows(connection, &merge).await?;
        }
    }
    rows(connection, "VACUUM").await?;
    apply_log(connection).await?;
    Ok(file_bytes(&copy.path))
}

/// Adds `weight` to the count of each value that `sql` returns.
async fn tally(
    database: &Path,
    sql: &str,
    weight: i64,
    counts: &mut BTreeMap<String, i64>,
) -> Result<(), String> {
    let copy = snapshot(database).await?;
    for row in rows(&copy.connection, sql).await? {
        *counts.entry(text(&row, 0)?).or_default() += weight;
    }
    Ok(())
}

/// Numbers of rows only in `synced` and only in `fresh`, counting duplicates.
async fn only_in_one(synced: &Path, fresh: &Path, sql: &str) -> Result<(u64, u64), String> {
    let mut counts = BTreeMap::new();
    tally(synced, sql, 1, &mut counts).await?;
    tally(fresh, sql, -1, &mut counts).await?;
    let mut only = (0, 0);
    for count in counts.into_values() {
        if count > 0 {
            only.0 += count.unsigned_abs();
        } else {
            only.1 += count.unsigned_abs();
        }
    }
    Ok(only)
}

pub(super) async fn graph_difference(
    synced: &Path,
    fresh: &Path,
) -> Result<GraphDifference, String> {
    let nodes = only_in_one(synced, fresh, "SELECT id FROM nodes").await?;
    let edges = "SELECT source || ' ' || target || ' ' || kind || ' ' || COALESCE(line, -1)
                 FROM edges";
    let edges = only_in_one(synced, fresh, edges).await?;
    Ok(GraphDifference {
        nodes_only_synced: nodes.0,
        nodes_only_fresh: nodes.1,
        edges_only_synced: edges.0,
        edges_only_fresh: edges.1,
    })
}

/// Paths of the indexed files, relative to the project, in order.
pub(super) async fn indexed_files(path: &Path) -> Result<Vec<String>, String> {
    let copy = snapshot(path).await?;
    let sql = "SELECT path FROM files ORDER BY path";
    let mut files = Vec::new();
    for row in rows(&copy.connection, sql).await? {
        files.push(text(&row, 0)?);
    }
    Ok(files)
}

/// Names of up to `count` functions and methods, chosen by `seed`.
pub(super) async fn symbol_names(
    path: &Path,
    count: usize,
    seed: u64,
) -> Result<Vec<String>, String> {
    let copy = snapshot(path).await?;
    let sql = "SELECT DISTINCT name FROM nodes
               WHERE kind IN ('function', 'method') ORDER BY name";
    let mut names = Vec::new();
    for row in rows(&copy.connection, sql).await? {
        names.push(text(&row, 0)?);
    }
    crate::stats::shuffle(&mut names, seed);
    names.truncate(count);
    Ok(names)
}
