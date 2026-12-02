#!/bin/bash
# Prints the version of the meticulous-backend .deb built from this checkout:
#
#   <base>+g<sha8>[.dirty]
#
# <base> is the workspace version in Cargo.toml, bumped by hand. <sha8> is the
# first 8 characters of the full commit hash: promotions between channels make
# new commits, so the base alone would repeat across different builds. Only
# the hash is used because meticulous-machine builds from a depth 2 checkout
# without usable tags, where git describe and commit counts do not work.
# ".dirty" marks tracked files that differ from the commit. Untracked files do
# not count: meticulous-machine writes repository-info.txt into the checkout.
#
# Every place that builds the package calls this script (build-deb.sh,
# packaging/build-deb-cross.sh, .github/workflows/package.yml). .git is not in
# the Docker build context, so it runs on the host and its output is passed in.
#
# Where git may not be able to read the checkout (the cross-build container
# bind-mounts it), the caller passes --from-env and the version computed
# outside as METICULOUS_BACKEND_VERSION: it is checked against the same grammar
# and printed unchanged. Without the flag the variable is ignored, so a stale
# one cannot label a build with a commit it was not made from.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Also a valid Debian version and safe in a file name.
VERSION_RE='^[0-9]+\.[0-9]+\.[0-9]+\+g[0-9a-f]{8}(\.dirty)?$'

die() {
    echo "packaging/version.sh: $*" >&2
    exit 1
}

from_env=0
case "$#:${1:-}" in
    0:) ;;
    1:--from-env) from_env=1 ;;
    *) die "usage: version.sh [--from-env]" ;;
esac

if [ "$from_env" = 1 ] && [ -n "${METICULOUS_BACKEND_VERSION:-}" ]; then
    [[ "$METICULOUS_BACKEND_VERSION" =~ $VERSION_RE ]] \
        || die "METICULOUS_BACKEND_VERSION='$METICULOUS_BACKEND_VERSION' is not <major>.<minor>.<patch>+g<sha8>[.dirty]"
    echo "$METICULOUS_BACKEND_VERSION"
    exit 0
fi

# The version line of the [workspace.package] table, not the first one in the file.
base=$(awk '
    /^\[/ { in_table = ($0 ~ /^\[workspace\.package\][ \t]*$/) }
    in_table && /^version[ \t]*=/ {
        line = $0
        sub(/^[^"]*"/, "", line)
        sub(/".*$/, "", line)
        print line
        exit
    }
' "$REPO_DIR/Cargo.toml") || die "cannot read $REPO_DIR/Cargo.toml"
[[ "$base" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
    || die "the [workspace.package] version in Cargo.toml is '$base', expected <major>.<minor>.<patch>"

command -v git >/dev/null || die "git is not installed"
# Inside a git hook or "git rebase --exec", GIT_DIR and friends point git at
# the calling repository whatever -C says.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars)
# An empty prefix means REPO_DIR is the top of its own repository, so HEAD is
# this checkout's commit and not that of a repository it happens to sit in.
prefix=$(git -C "$REPO_DIR" rev-parse --show-prefix) \
    || die "$REPO_DIR is not a git checkout git can read (in the cross-build container, pass METICULOUS_BACKEND_VERSION)"
[ -z "$prefix" ] || die "$REPO_DIR is not the top of a git checkout"
commit=$(git -C "$REPO_DIR" rev-parse HEAD) || die "cannot resolve HEAD in $REPO_DIR"
[[ "$commit" =~ ^[0-9a-f]{40,}$ ]] || die "unexpected commit hash '$commit'"
sha8=$(printf '%s' "$commit" | cut -c1-8)

dirty=""
rc=0
git -C "$REPO_DIR" diff --quiet --ignore-submodules=untracked HEAD -- || rc=$?
case "$rc" in
    0) ;;
    1) dirty=".dirty" ;;
    *) die "git diff failed in $REPO_DIR (exit $rc)" ;;
esac

version="${base}+g${sha8}${dirty}"
[[ "$version" =~ $VERSION_RE ]] || die "computed version '$version' is malformed"
echo "$version"
