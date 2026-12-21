//! `meticulous-backend migrate-db`, the command meticulous-machine's app update
//! installer runs on the installed backend before it replaces it with one that
//! needs an older database. The installer depends on its name, its argument,
//! `HISTORY_PATH` and its exit status; renaming or loosening any of them would
//! only show on a machine, as a downgrade that is refused or one that starts
//! the older backend on a database it cannot read. What the migration does to
//! the data is tested in `crates/history/tests/migrations.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::{Command, Output};

use history::{DB_VERSION_REQUIRED, HistoryDb, HistoryPaths, LocalZone, migrate::revision_ids};

fn migrate_db(history: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_meticulous-backend"))
        .arg("migrate-db")
        .args(args)
        .env("HISTORY_PATH", history)
        .output()
        .expect("run the backend")
}

fn open(root: &Path) -> HistoryDb {
    let paths = HistoryPaths::new(root.join("history"), root.join("dbmigrations"));
    HistoryDb::open(paths, LocalZone::System).expect("open the database")
}

#[test]
fn migrates_the_machines_database_and_says_so_with_its_exit_status() {
    let root = tempfile::tempdir().unwrap();
    let history = root.path().join("history");
    let older = revision_ids().into_iter().rev().nth(1).unwrap();
    open(root.path()).migrate().unwrap();

    for target in [older, older, DB_VERSION_REQUIRED] {
        let output = migrate_db(&history, &[target]);
        assert!(output.status.success(), "{target}: {output:?}");
        assert_eq!(
            open(root.path()).current_revision().unwrap().as_deref(),
            Some(target)
        );
    }
}

#[test]
fn fails_and_changes_nothing_when_it_cannot_migrate() {
    let root = tempfile::tempdir().unwrap();
    let history = root.path().join("history");

    // No database: nothing to migrate, and none appears.
    let output = migrate_db(&history, &[DB_VERSION_REQUIRED]);
    assert!(!output.status.success(), "{output:?}");
    assert!(!history.join("history.sqlite").exists());

    let running = open(root.path());
    running.migrate().unwrap();
    let older = revision_ids().into_iter().rev().nth(1).unwrap();
    // The backend still runs.
    let output = migrate_db(&history, &[older]);
    assert!(!output.status.success(), "{output:?}");
    drop(running);
    // A revision of another backend, and no revision at all.
    for args in [&["ffffffffffff"][..], &[]] {
        let output = migrate_db(&history, args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
    }
    assert_eq!(
        open(root.path()).current_revision().unwrap().as_deref(),
        Some(DB_VERSION_REQUIRED)
    );
}
