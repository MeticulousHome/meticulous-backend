//! `packaging/db-revision.sh` against the constant it reads.
//!
//! The .deb states the database revision its backend needs in the control
//! field `Meticulous-Db-Revision`, and the packaging reads that value from the
//! source with the script. It must print `DB_VERSION_REQUIRED` exactly, and
//! fail when it cannot tell: a wrong revision in the package would let an
//! installer put a backend on a database it does not fit.
//!
//! `--known` prints the chain the field `Meticulous-Db-Revisions` states. The
//! installer reads from it which of two revisions is the older one, and with
//! that whether an update has to migrate the database down first.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use history::migrate::{DB_VERSION_REQUIRED, revision_ids};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn script() -> PathBuf {
    repo_root().join("packaging/db-revision.sh")
}

/// Runs the script from `cwd`, as the builds do with `bash`.
fn run(cwd: &Path, args: &[&Path]) -> Output {
    Command::new("bash")
        .arg(script())
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("bash runs packaging/db-revision.sh")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// The script's answer for a source file with this content.
fn run_on(content: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mod.rs");
    std::fs::write(&file, content).unwrap();
    run(dir.path(), &[&file])
}

fn assert_refused(content: &str, reason: &str) {
    let output = run_on(content);
    assert!(
        !output.status.success(),
        "accepted {content:?} and printed {:?}",
        stdout(&output)
    );
    assert_eq!(stdout(&output), "", "printed a revision for {content:?}");
    assert!(
        stderr(&output).contains(reason),
        "stderr for {content:?} does not say {reason:?}: {}",
        stderr(&output)
    );
}

#[test]
fn prints_the_constant_of_this_checkout() {
    let output = run(&repo_root(), &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), format!("{DB_VERSION_REQUIRED}\n"));
}

#[test]
fn the_default_path_does_not_depend_on_the_working_directory() {
    let elsewhere = tempfile::tempdir().unwrap();
    let output = run(elsewhere.path(), &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), format!("{DB_VERSION_REQUIRED}\n"));
}

#[test]
fn reads_the_file_it_is_given() {
    let source = repo_root().join("crates/history/src/migrate/mod.rs");
    let output = run(&repo_root(), &[&source]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), format!("{DB_VERSION_REQUIRED}\n"));

    let output = run_on(
        "//! Another revision than this checkout's.\n\
         pub const DB_VERSION_REQUIRED: &str = \"0123456789ab\";\n\
         pub const OTHER: &str = \"ffffffffffff\";\n",
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "0123456789ab\n");
}

#[test]
fn the_constant_is_an_alembic_revision_id() {
    // What the script, and every reader of the control field, accepts.
    assert_eq!(DB_VERSION_REQUIRED.len(), 12);
    assert!(
        DB_VERSION_REQUIRED
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
}

#[test]
fn fails_without_the_constant() {
    assert_refused(
        "pub const OTHER: &str = \"c4d2e9f1a7b3\";\n",
        "no DB_VERSION_REQUIRED",
    );
    // A mention is not a declaration.
    assert_refused(
        "/// See DB_VERSION_REQUIRED = \"c4d2e9f1a7b3\";\nuse x::DB_VERSION_REQUIRED;\n",
        "no DB_VERSION_REQUIRED",
    );
    assert_refused("", "no DB_VERSION_REQUIRED");
}

#[test]
fn fails_with_two_constants() {
    assert_refused(
        "pub const DB_VERSION_REQUIRED: &str = \"c4d2e9f1a7b3\";\n\
         mod old {\n    pub const DB_VERSION_REQUIRED: &str = \"0123456789ab\";\n}\n",
        "expected one",
    );
    // Also when both say the same.
    assert_refused(
        "pub const DB_VERSION_REQUIRED: &str = \"c4d2e9f1a7b3\";\n\
         const DB_VERSION_REQUIRED: &str = \"c4d2e9f1a7b3\";\n",
        "expected one",
    );
}

#[test]
fn fails_when_the_value_is_not_twelve_lowercase_hex() {
    for value in [
        "",
        "c4d2e9f1a7b",
        "c4d2e9f1a7b3a",
        "C4D2E9F1A7B3",
        "c4d2e9f1a7bg",
        "c4d2 e9f1a7b3",
        "head",
    ] {
        assert_refused(
            &format!("pub const DB_VERSION_REQUIRED: &str = \"{value}\";\n"),
            "12 character lowercase hex",
        );
    }
    // Not a string literal on the declaration's line.
    assert_refused(
        "pub const DB_VERSION_REQUIRED: &str = HEAD;\n",
        "12 character lowercase hex",
    );
    assert_refused(
        "pub const DB_VERSION_REQUIRED: &str =\n    \"c4d2e9f1a7b3\";\n",
        "12 character lowercase hex",
    );
}

#[test]
fn fails_on_a_missing_file_and_on_extra_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("mod.rs");
    let output = run(dir.path(), &[&missing]);
    assert!(!output.status.success());
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("cannot read"),
        "{}",
        stderr(&output)
    );

    let source = repo_root().join("crates/history/src/migrate/mod.rs");
    let output = run(&repo_root(), &[&source, &source]);
    assert!(!output.status.success());
    assert_eq!(stdout(&output), "");
    assert!(stderr(&output).contains("usage:"), "{}", stderr(&output));
}

#[test]
fn known_prints_the_chain_of_this_checkout_oldest_first() {
    let expected = format!("{}\n", revision_ids().join(" "));
    let elsewhere = tempfile::tempdir().unwrap();
    let source = repo_root().join("crates/history/src/migrate/revisions.rs");
    for args in [
        &[Path::new("--known")][..],
        &[Path::new("--known"), &source][..],
    ] {
        let output = run(elsewhere.path(), args);
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(stdout(&output), expected);
    }
}

/// A chain read wrong would make the installer take a newer revision for an
/// older one, or miss that a package can migrate the database at all.
#[test]
fn known_fails_when_it_cannot_read_the_whole_chain() {
    let entry = |id: &str, down: &str| {
        format!("    Revision {{\n        id: {id},\n        down: {down},\n    }},\n")
    };
    let array = |count: usize, entries: &[String]| {
        format!(
            "pub const REVISIONS: [Revision; {count}] = [\n{}];\n",
            entries.concat()
        )
    };
    let first = entry("\"0123456789ab\"", "None");
    let second = entry("\"ba9876543210\"", "Some(\"0123456789ab\")");

    let known = |content: &str| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("revisions.rs");
        std::fs::write(&file, content).unwrap();
        run(dir.path(), &[Path::new("--known"), &file])
    };
    let output = known(&array(2, &[first.clone(), second.clone()]));
    assert_eq!(stdout(&output), "0123456789ab ba9876543210\n");

    for (content, reason) in [
        (String::new(), "no REVISIONS array"),
        // Not closed: the file was cut or the layout changed.
        (
            array(1, std::slice::from_ref(&first)).replace("];\n", ""),
            "no REVISIONS array",
        ),
        (array(0, &[]), "read 0 revisions"),
        (
            array(3, &[first.clone(), second.clone()]),
            "read 2 revisions",
        ),
        (
            array(2, &[second.clone(), first.clone()]),
            "does not follow",
        ),
        (array(2, &[first.clone(), first.clone()]), "does not follow"),
        (
            array(1, &[entry("FIRST", "None")]),
            "12 character lowercase hex",
        ),
        (
            array(1, &[entry("\"0123456789AB\"", "None")]),
            "12 character lowercase hex",
        ),
    ] {
        let output = known(&content);
        assert!(!output.status.success(), "accepted {content:?}");
        assert_eq!(stdout(&output), "", "printed a chain for {content:?}");
        assert!(
            stderr(&output).contains(reason),
            "stderr for {content:?} does not say {reason:?}: {}",
            stderr(&output)
        );
    }
}
