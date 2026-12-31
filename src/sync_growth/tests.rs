use std::collections::BTreeMap;

use super::checkpoints;
use super::database::{compacted_bytes, footprint, graph_difference, ObjectSize};
use super::edit::EditKind;
use super::edited_files;
use super::largest_growth;
use super::no_branch_databases;
use super::sync_changes;
use super::Runner;
use super::BRANCH;
use crate::isolation::IsolatedEnv;

async fn database(path: &std::path::Path, statements: &str) {
    let database = libsql::Builder::new_local(path).build().await.unwrap();
    let connection = database.connect().unwrap();
    connection.execute_batch(statements).await.unwrap();
}

const FILLED: &str = "PRAGMA journal_mode = DELETE;
    CREATE TABLE symbols (id INTEGER PRIMARY KEY, name TEXT);
    CREATE INDEX symbols_name ON symbols (name);
    WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
    INSERT INTO symbols SELECT i, printf('%0200d', i) FROM n;
    DELETE FROM symbols WHERE id % 2 = 0;";

#[tokio::test]
async fn footprint_attributes_the_file_to_tables_and_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    database(&path, FILLED).await;

    let measured = footprint(&path).await.unwrap();

    assert_eq!(measured.file_bytes, std::fs::metadata(&path).unwrap().len());
    assert_eq!(
        measured.page_count * measured.page_size,
        measured.file_bytes
    );
    assert_eq!(measured.rows["symbols"], 2000);
    assert!(measured.objects["symbols"].bytes > 0);
    assert!(measured.objects["symbols_name"].bytes > 0);
    // Deleting every other row leaves half-empty pages behind.
    assert!(measured.objects["symbols"].unused > measured.objects["symbols"].bytes / 4);
}

#[tokio::test]
async fn compaction_is_measured_on_a_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    database(&path, FILLED).await;
    let before = std::fs::read(&path).unwrap();

    let compacted = compacted_bytes(&path, false).await.unwrap();

    assert!(compacted < before.len() as u64 * 3 / 4, "{compacted}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn graph_difference_counts_symbols_and_edges_of_each_side() {
    let dir = tempfile::tempdir().unwrap();
    let schema = "CREATE TABLE nodes (id TEXT);
        CREATE TABLE edges (source TEXT, target TEXT, kind TEXT, line INTEGER);";
    let synced = dir.path().join("synced");
    let fresh = dir.path().join("fresh");
    database(
        &synced,
        &format!(
            "{schema} INSERT INTO nodes VALUES ('a'), ('b'), ('stale');
             INSERT INTO edges VALUES ('a', 'b', 'calls', 1), ('a', 'b', 'calls', 1);"
        ),
    )
    .await;
    database(
        &fresh,
        &format!(
            "{schema} INSERT INTO nodes VALUES ('a'), ('b');
             INSERT INTO edges VALUES ('a', 'b', 'calls', 1), ('b', 'a', 'uses', NULL);"
        ),
    )
    .await;

    let difference = graph_difference(&synced, &fresh).await.unwrap();

    assert_eq!(difference.nodes_only_synced, 1);
    assert_eq!(difference.nodes_only_fresh, 0);
    assert_eq!(difference.edges_only_synced, 1);
    assert_eq!(difference.edges_only_fresh, 1);
}

#[test]
fn every_edit_is_undone_exactly() {
    for kind in EditKind::ALL {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "fn a() {}\n// last line").unwrap();

        let edit = kind.apply(&path).unwrap();
        assert_ne!(
            std::fs::read_to_string(&path).ok().as_deref(),
            Some("fn a() {}\n// last line"),
            "{kind:?} changed nothing"
        );
        edit.undo().unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fn a() {}\n// last line",
            "{kind:?}"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "{kind:?}"
        );
    }
}

#[test]
fn checkpoints_are_spread_evenly_and_end_at_the_last_step() {
    assert_eq!(checkpoints(1000, 4), [250, 500, 750, 1000]);
    assert_eq!(checkpoints(10, 3), [3, 6, 10]);
    assert_eq!(checkpoints(2, 5), [1, 2]);
    assert_eq!(checkpoints(5, 0), [5]);
}

#[test]
fn growth_is_ranked_by_table_and_index() {
    let size = |bytes, unused| ObjectSize { bytes, unused };
    let fresh = BTreeMap::from([
        ("edges".to_owned(), size(100, 10)),
        ("nodes".to_owned(), size(100, 10)),
        ("same".to_owned(), size(50, 0)),
    ]);
    let synced = BTreeMap::from([
        ("edges".to_owned(), size(120, 30)),
        ("nodes".to_owned(), size(180, 60)),
        ("same".to_owned(), size(50, 0)),
        ("new".to_owned(), size(8, 8)),
    ]);

    let growth = largest_growth(&synced, &fresh, 3);

    let named: Vec<(&str, u64, u64, u64)> = growth
        .iter()
        .map(|g| {
            (
                g.name.as_str(),
                g.fresh_bytes,
                g.synced_bytes,
                g.synced_unused,
            )
        })
        .collect();
    assert_eq!(
        named,
        [
            ("nodes", 100, 180, 60),
            ("edges", 100, 120, 30),
            ("new", 0, 8, 8)
        ]
    );
}

#[tokio::test]
async fn footprint_includes_what_is_still_in_the_write_ahead_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let writer = libsql::Builder::new_local(&path).build().await.unwrap();
    let connection = writer.connect().unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE symbols (name TEXT);
             INSERT INTO symbols VALUES ('a'), ('b'), ('c');",
        )
        .await
        .unwrap();

    // The writer is still open, so nothing has left the log.
    let measured = footprint(&path).await.unwrap();

    assert!(measured.wal_bytes > 0);
    assert_eq!(measured.rows["symbols"], 3);
}

#[tokio::test]
async fn merging_full_text_segments_is_measured() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut statements = String::from(
        "PRAGMA journal_mode = DELETE;
         CREATE VIRTUAL TABLE words USING fts5(body);
         INSERT INTO words(words, rank) VALUES('automerge', 0);
         INSERT INTO words(words, rank) VALUES('crisismerge', 1000);",
    );
    for row in 1..=300 {
        statements.push_str(&format!(
            "INSERT INTO words(rowid, body) VALUES({row}, hex(randomblob(300)));"
        ));
    }
    statements.push_str("DELETE FROM words WHERE rowid % 2 = 0;");
    database(&path, &statements).await;

    let vacuumed = compacted_bytes(&path, false).await.unwrap();
    let merged = compacted_bytes(&path, true).await.unwrap();

    assert!(merged < vacuumed, "{merged} >= {vacuumed}");
}

#[cfg(unix)]
#[test]
fn undoing_an_edit_keeps_the_file_mode() {
    use std::os::unix::fs::PermissionsExt;

    for kind in EditKind::ALL {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.py");
        std::fs::write(&path, "print()\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        kind.apply(&path).unwrap().undo().unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "{kind:?}");
    }
}

#[test]
fn the_number_of_changed_files_is_read_from_either_sync_summary() {
    assert_eq!(sync_changes("Synced (+1 ~2 -3) in 8ms"), Some(6));
    assert_eq!(sync_changes("\u{2714} Synced (+0 ~0 -0) in 8ms\n"), Some(0));
    assert_eq!(
        sync_changes("sync done \u{2014} 0 added, 4 modified, 1 removed in 2ms"),
        Some(5)
    );
    assert_eq!(sync_changes("nothing to see"), None);
}

#[test]
fn a_branch_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".tokensave")).unwrap();
    no_branch_databases(dir.path()).unwrap();

    let branches = dir.path().join(".tokensave/branches");
    std::fs::create_dir_all(&branches).unwrap();
    std::fs::write(branches.join("other.db"), "").unwrap();

    assert!(no_branch_databases(dir.path()).is_err());
}

#[tokio::test]
async fn a_clone_has_one_branch_and_no_remote() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let runner = Runner {
        iso: IsolatedEnv::new("balanced").unwrap(),
        binary: "unused".into(),
    };
    let identity = ["-c", "user.name=test", "-c", "user.email=test@example.com"];
    runner
        .git(&source, &["init", "--quiet", "--initial-branch=main"])
        .await
        .unwrap();
    let commit = [
        &identity[..],
        &["commit", "--quiet", "--allow-empty", "-m", "first"],
    ]
    .concat();
    runner.git(&source, &commit).await.unwrap();

    let clone = runner.clone(&source, "project", "HEAD").await.unwrap();

    let refs = runner
        .git(&clone, &["for-each-ref", "--format=%(refname)"])
        .await
        .unwrap();
    assert_eq!(refs.trim(), format!("refs/heads/{BRANCH}"));
}

#[test]
fn only_indexed_files_with_a_wanted_extension_are_edited() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.rs", "too-large.rs", "b.md"] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    // The index holds no row for the file that is over its size limit.
    let indexed = ["a.rs", "b.md", "gone.rs"].map(str::to_owned);

    let files = edited_files(dir.path(), &indexed, &["rs".to_owned()], 1).unwrap();

    assert_eq!(files, [dir.path().join("a.rs")]);
}
