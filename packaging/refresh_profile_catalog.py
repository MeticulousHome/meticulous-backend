#!/usr/bin/env python3
"""Refresh the template catalog snapshot the package ships (profile_catalog/).

The backend offers the profile templates of its channel's manifest
(crates/backend/src/template_catalog). The package carries a snapshot of the
published catalog so a machine that never goes online has them; this script
replaces that snapshot with what is published now:

    <base>/index.json
    <base>/<channel>/manifest.json    for each channel the index lists
    <base>/images/<md5>.png           for each artwork file a manifest lists

Every file is checked as it is downloaded (schema, channel, size, MD5) and the
folder is only replaced when all of it is there. The manifests are written as
published, byte for byte. Afterwards run the backend's own check of the
snapshot and commit the result:

    cargo test -p meticulous-backend template_catalog

Usage: python3 packaging/refresh_profile_catalog.py [--base URL] [--out DIR]
The base defaults to PROFILE_CATALOG_URL, then to the backend's own constant.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
import urllib.error
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
BACKEND_SOURCE = REPO_ROOT / "crates" / "backend" / "src" / "template_catalog" / "mod.rs"
# The channels the binary has a manifest built in for (bundled.rs).
CHANNELS = ["stable", "beta", "nightly"]
SCHEMA = 1
IMAGE_ROUTE = "/api/v1/profile/image/"
IMAGE_NAME = re.compile(r"^[0-9a-f]{32}\.png$")
# The backend's limits (manifest.rs): it refuses anything larger.
MAX_MANIFEST_BYTES = 2 * 1024 * 1024
MAX_IMAGE_BYTES = 4 * 1024 * 1024
TIMEOUT_SECONDS = 30


class CatalogError(Exception):
    pass


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """The backend follows no redirect when it fetches the catalog; a tree it
    could not read must not become its snapshot."""

    def redirect_request(self, *args, **kwargs):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def default_base() -> str:
    """The base URL built into the backend, the one place that names it."""
    found = re.search(r'DEFAULT_BASE_URL: &str =\s*"([^"]+)"', BACKEND_SOURCE.read_text())
    if not found:
        raise CatalogError(f"no DEFAULT_BASE_URL in {BACKEND_SOURCE}")
    return found.group(1)


def fetch(url: str, max_bytes: int) -> bytes:
    if not url.startswith(("https://", "http://")):
        raise CatalogError(f"{url} is not an http(s) URL")
    try:
        with OPENER.open(url, timeout=TIMEOUT_SECONDS) as response:
            if response.status != 200:
                raise CatalogError(f"{url} answered HTTP {response.status}")
            body = response.read(max_bytes + 1)
    except (urllib.error.URLError, TimeoutError) as error:
        raise CatalogError(f"{url} could not be fetched: {error}") from error
    if len(body) > max_bytes:
        raise CatalogError(f"{url} is larger than {max_bytes} bytes")
    return body


def parse(url: str, body: bytes) -> dict:
    try:
        document = json.loads(body)
    except ValueError as error:
        raise CatalogError(f"{url} is not JSON: {error}") from error
    if not isinstance(document, dict) or document.get("schema") != SCHEMA:
        raise CatalogError(f"{url} is not a schema {SCHEMA} document")
    return document


def listed_images(url: str, manifest: dict) -> dict:
    """The artwork a manifest lists, by name, and a check that every template's
    image is among it."""
    images = {}
    for image in manifest.get("images", []):
        name, md5, size = image.get("name"), image.get("md5"), image.get("bytes")
        if not IMAGE_NAME.match(str(name)) or name != f"{md5}.png":
            raise CatalogError(f"{url}: image {name!r} is not named <md5>.png")
        if not isinstance(size, int) or not 0 < size <= MAX_IMAGE_BYTES:
            raise CatalogError(f"{url}: image {name} has no acceptable size")
        images[name] = image
    for group in ("default", "community"):
        for entry in manifest.get(group, []):
            profile = entry.get("profile", {})
            image = (profile.get("display") or {}).get("image")
            if image and image.removeprefix(IMAGE_ROUTE) not in images:
                raise CatalogError(f"{url}: {profile.get('id')} shows unlisted image {image}")
    return images


def download(base: str, out: Path) -> list[str]:
    """Download the published catalog into the empty folder ``out`` and return
    a line per channel for the summary."""
    index_url = f"{base}/index.json"
    index_body = fetch(index_url, MAX_MANIFEST_BYTES)
    index = parse(index_url, index_body)
    if index.get("channels") != CHANNELS:
        raise CatalogError(
            f"{index_url} lists the channels {index.get('channels')}, "
            f"the backend is built for {CHANNELS}"
        )
    (out / "index.json").write_bytes(index_body)

    images = {}
    summary = []
    for channel in CHANNELS:
        url = f"{base}/{channel}/manifest.json"
        body = fetch(url, MAX_MANIFEST_BYTES)
        manifest = parse(url, body)
        version = manifest.get("version")
        if manifest.get("channel") != channel or not isinstance(version, int) or version < 1:
            raise CatalogError(f"{url} is not the manifest of {channel} with a version")
        images.update(listed_images(url, manifest))
        (out / channel).mkdir()
        (out / channel / "manifest.json").write_bytes(body)
        summary.append(
            f"{channel}: version {version}, {len(manifest.get('default', []))} default, "
            f"{len(manifest.get('community', []))} community"
        )

    (out / "images").mkdir()
    for name, image in sorted(images.items()):
        url = f"{base}/images/{name}"
        body = fetch(url, image["bytes"])
        if len(body) != image["bytes"] or hashlib.md5(body).hexdigest() != image["md5"]:
            raise CatalogError(f"{url} does not have the size and MD5 its manifest lists")
        (out / "images" / name).write_bytes(body)
    summary.append(f"{len(images)} artwork files")
    return summary


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--base", help="where the catalog is published")
    parser.add_argument("--out", type=Path, default=REPO_ROOT / "profile_catalog")
    args = parser.parse_args()

    try:
        base = (args.base or os.getenv("PROFILE_CATALOG_URL") or default_base()).rstrip("/")
        if "PLACEHOLDER" in base:
            raise CatalogError(f"{base} is a placeholder: pass --base")
        out = args.out.resolve()
        out.parent.mkdir(parents=True, exist_ok=True)
        staging = Path(tempfile.mkdtemp(prefix=".profile_catalog.", dir=out.parent))
        try:
            summary = download(base, staging)
            if out.exists():
                shutil.rmtree(out)
            staging.rename(out)
        finally:
            shutil.rmtree(staging, ignore_errors=True)
    except CatalogError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    print(f"{out} now holds the catalog published at {base}")
    for line in summary:
        print(f"  {line}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
