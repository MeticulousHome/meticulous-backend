#!/bin/bash
# Prints the history database revision this checkout's backend needs: the
# value of DB_VERSION_REQUIRED in crates/history/src/migrate/mod.rs.
#
#   db-revision.sh [<path to migrate/mod.rs>]
#
# The .deb states it in its control field Meticulous-Db-Revision, so whoever
# installs the package can tell, without running it, whether it fits the
# database a machine has.
#
# Every place that builds the package calls this script (Dockerfile.deb,
# packaging/build-deb-cross.sh), and .github/workflows/package.yml compares
# the built package with it. It reads the source instead of asking the binary
# because the package is also assembled where the binary cannot run (the
# cross-build). Dockerfile.deb passes the path: its packager stage only has
# this script and that one source file.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

die() {
    echo "packaging/db-revision.sh: $*" >&2
    exit 1
}

case "$#" in
    0) source_file="$REPO_DIR/crates/history/src/migrate/mod.rs" ;;
    1) source_file="$1" ;;
    *) die "usage: db-revision.sh [<path to migrate/mod.rs>]" ;;
esac
if [ ! -f "$source_file" ] || [ ! -r "$source_file" ]; then
    die "cannot read $source_file"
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
