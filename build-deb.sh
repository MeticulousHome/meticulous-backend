#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# The workspace version plus the commit, see packaging/version.sh. Computed
# here because .git is not in the Docker build context.
VERSION=$(bash "$SCRIPT_DIR/packaging/version.sh")
ARCH="${1:-arm64}"
OUTPUT_DIR="${2:-$SCRIPT_DIR/out}"

echo "Building meticulous-backend ${VERSION} for ${ARCH}"

docker build \
    -f "$SCRIPT_DIR/Dockerfile.deb" \
    --platform "linux/$ARCH" \
    --build-arg VERSION="$VERSION" \
    --build-arg ARCH="$ARCH" \
    --output "type=local,dest=$OUTPUT_DIR" \
    "$SCRIPT_DIR"

DEB="$OUTPUT_DIR/meticulous-backend_${VERSION}_${ARCH}.deb"
if [ ! -f "$DEB" ]; then
    echo "build-deb.sh: the build did not write $DEB" >&2
    exit 1
fi
echo "Built: $DEB"
