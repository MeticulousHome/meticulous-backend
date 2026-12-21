#!/bin/bash
# Prints what this checkout's backend knows of the history database schema,
# read from the source in crates/history/src/migrate.
#
#   db-revision.sh [<path to migrate/mod.rs>]
#       the revision the backend needs: the value of DB_VERSION_REQUIRED
#   db-revision.sh --known [<path to migrate/revisions.rs>]
#       every revision it can migrate from and to: the ids of REVISIONS,
#       oldest first, separated by spaces
#
# The .deb states them in its control fields Meticulous-Db-Revision and
# Meticulous-Db-Revisions, so whoever installs the package can tell, without
# running it, whether it fits the database a machine has, and if not, which
# of two backends can migrate it. Meticulous-Db-Revisions also says that the
# binary has `meticulous-backend migrate-db`: no package had the field before
# the command existed, and the command must stay for as long as the field does.
#
# Every place that builds the package calls this script (Dockerfile.deb,
# packaging/build-deb-cross.sh), and .github/workflows/package.yml compares
# the built package with it. It reads the source instead of asking the binary
# because the package is also assembled where the binary cannot run (the
# cross-build). Dockerfile.deb passes the paths: its packager stage only has
# this script and those source files.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MIGRATE_DIR="$REPO_DIR/crates/history/src/migrate"

die() {
    echo "packaging/db-revision.sh: $*" >&2
    exit 1
}

known=""
if [ "${1:-}" = --known ]; then
    known=1
    shift
fi
case "$#" in
    0) if [ -n "$known" ]; then source_file="$MIGRATE_DIR/revisions.rs"; else source_file="$MIGRATE_DIR/mod.rs"; fi ;;
    1) source_file="$1" ;;
    *) die "usage: db-revision.sh [--known] [<path to the source file>]" ;;
esac
if [ ! -f "$source_file" ] || [ ! -r "$source_file" ]; then
    die "cannot read $source_file"
fi

# The ids of REVISIONS. Each entry names the one before it, so an entry this
# does not read, or reads wrong, breaks the chain or the count and fails here.
known_revisions() {
    local line state=before count=0 expected="" previous=None id="" revisions=""
    while IFS= read -r line; do
        case "$state" in
            before)
                if [[ "$line" =~ ^pub\ const\ REVISIONS:\ \[Revision\;\ ([0-9]+)\]\ =\ \[$ ]]; then
                    expected="${BASH_REMATCH[1]}"
                    state=inside
                fi
                continue
                ;;
            after) continue ;;
        esac
        if [ "$line" = "];" ]; then
            state=after
        elif [[ "$line" =~ ^\ {8}id:\ (.*),$ ]]; then
            id="${BASH_REMATCH[1]}"
            [[ "$id" =~ ^\"[0-9a-f]{12}\"$ ]] \
                || die "a revision id in $source_file is not a 12 character lowercase hex string: $id"
            revisions="$revisions ${id//\"/}"
            count=$((count + 1))
        elif [[ "$line" =~ ^\ {8}down:\ (.*),$ ]]; then
            [ "${BASH_REMATCH[1]}" = "$previous" ] \
                || die "revision $id in $source_file does not follow $previous: ${BASH_REMATCH[1]}"
            previous="Some($id)"
        fi
    done < "$source_file"
    [ "$state" = after ] || die "no REVISIONS array in $source_file"
    { [ "$count" = "$expected" ] && [ "$count" -gt 0 ] && [ "$previous" = "Some($id)" ]; } \
        || die "read $count revisions in $source_file, expected $expected"
    echo "${revisions# }"
}

if [ -n "$known" ]; then
    known_revisions
    exit 0
fi

# Every declaration of the constant, whatever its value looks like: a second
# one, or one that is not a plain string literal on its line, must fail here
# and not label the package with a guess.
declarations=$(grep -E '^[[:space:]]*(pub(\([a-z]+\))?[[:space:]]+)?const[[:space:]]+DB_VERSION_REQUIRED[[:space:]]*:' "$source_file" || true)
[ -n "$declarations" ] || die "no DB_VERSION_REQUIRED constant in $source_file"
count=$(printf '%s\n' "$declarations" | wc -l | tr -d '[:space:]')
[ "$count" = 1 ] || die "$count DB_VERSION_REQUIRED constants in $source_file, expected one"

revision=$(printf '%s\n' "$declarations" \
    | sed -n -E 's/^[^=]*=[[:space:]]*"([^"]*)"[[:space:]]*;.*$/\1/p')
# An alembic revision id, as the alembic_version table stores it.
[[ "$revision" =~ ^[0-9a-f]{12}$ ]] \
    || die "DB_VERSION_REQUIRED in $source_file is not a 12 character lowercase hex string: $declarations"
echo "$revision"
