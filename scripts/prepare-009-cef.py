#!/usr/bin/env python3
"""Fetch and verify the CEF archive pinned by artifacts/cef.lock.json.

Prints a CEF_PATH root suitable for cef-rs after preparing the platform directory.
The Rust binding build can then reuse this verified tree instead of downloading CEF.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform as host_platform
import shutil
import sys
import tarfile
import urllib.request
from pathlib import Path

REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
LOCK_PATH = REPOSITORY_ROOT / "artifacts" / "cef.lock.json"
PLATFORM_DIRS = {
    "linux_arm64": "cef_linux_aarch64",
    "linux_amd64": "cef_linux_x86_64",
    "osx_arm64": "cef_macos_aarch64",
}


def detect_platform() -> str:
    machine = host_platform.machine().lower()
    if sys.platform == "linux" and machine in {"aarch64", "arm64"}:
        return "linux_arm64"
    if sys.platform == "linux" and machine in {"x86_64", "amd64"}:
        return "linux_amd64"
    if sys.platform == "darwin" and machine in {"aarch64", "arm64"}:
        return "osx_arm64"
    raise SystemExit(f"unsupported host for locked CEF: {sys.platform}/{machine}")


def digest(path: Path) -> tuple[int, str, str]:
    size = 0
    sha256 = hashlib.sha256()
    sha1 = hashlib.sha1()
    with path.open("rb") as archive:
        while chunk := archive.read(4 * 1024 * 1024):
            size += len(chunk)
            sha256.update(chunk)
            sha1.update(chunk)
    return size, sha256.hexdigest(), sha1.hexdigest()


def fetch_archive(entry: dict[str, object], archive_path: Path) -> None:
    archive_path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    partial_path = archive_path.with_suffix(archive_path.suffix + ".part")
    if partial_path.exists():
        partial_path.unlink()
    request = urllib.request.Request(
        str(entry["url"]), headers={"User-Agent": "OmO-Spec009-CEF-lock/1"}
    )
    try:
        with urllib.request.urlopen(request, timeout=120) as response, partial_path.open("wb") as output:
            shutil.copyfileobj(response, output, length=4 * 1024 * 1024)
        os.replace(partial_path, archive_path)
    finally:
        if partial_path.exists():
            partial_path.unlink()


def prepare(platform_key: str, cache_root: Path) -> Path:
    lock = json.loads(LOCK_PATH.read_text(encoding="utf-8"))
    if lock.get("schema") != "omo-cef-lock/1":
        raise SystemExit("unsupported CEF lock schema")
    entry = lock["platforms"].get(platform_key)
    if entry is None:
        raise SystemExit(f"CEF lock has no platform {platform_key}")

    archive_path = cache_root / "archives" / str(entry["archive"])
    if not archive_path.exists():
        fetch_archive(entry, archive_path)

    size, sha256, sha1 = digest(archive_path)
    if size != entry["size_bytes"] or sha256 != entry["sha256"] or sha1 != entry["upstream_sha1"]:
        raise SystemExit(
            f"CEF archive verification failed for {platform_key}: "
            f"size={size} sha256={sha256} sha1={sha1}"
        )

    cef_version = str(lock["cef_version"]).split("+", 1)[0]
    version_root = cache_root / cef_version
    platform_root = version_root / PLATFORM_DIRS[platform_key]
    metadata_path = platform_root / "archive.json"
    if platform_root.is_dir() and metadata_path.is_file():
        metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
        if metadata.get("name") == entry["archive"] and (platform_root / "include").is_dir():
            return cache_root
        raise SystemExit(f"existing CEF cache has mismatched metadata: {platform_root}")
    if platform_root.exists():
        raise SystemExit(f"refusing to replace incomplete CEF cache directory: {platform_root}")

    version_root.mkdir(parents=True, exist_ok=True, mode=0o700)
    staging = version_root / f".extract-{platform_key}-{os.getpid()}"
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(mode=0o700)
    try:
        with tarfile.open(archive_path, mode="r:bz2") as archive:
            archive.extractall(staging, filter="data")
        archive_root = staging / str(entry["archive"]).removesuffix(".tar.bz2")
        if not archive_root.is_dir():
            raise SystemExit(f"unexpected CEF archive layout: {entry['archive']}")
        release = archive_root / "Release"
        if not release.is_dir():
            raise SystemExit("CEF archive is missing Release/")

        prepared = staging / "prepared"
        release.rename(prepared)
        required = ["CMakeLists.txt", "cmake", "include", "libcef_dll", "CREDITS.html"]
        for name in required:
            source = archive_root / name
            if not source.exists():
                raise SystemExit(f"CEF archive is missing {name}")
            source.rename(prepared / name)
        if not platform_key.startswith("osx_"):
            resources = archive_root / "Resources"
            if not resources.is_dir():
                raise SystemExit("CEF archive is missing Resources/")
            for item in resources.iterdir():
                shutil.move(str(item), str(prepared / item.name))

        metadata = {
            "type": "minimal",
            "name": entry["archive"],
            "sha1": entry["upstream_sha1"],
        }
        (prepared / "archive.json").write_text(
            json.dumps(metadata, indent=2) + "\n", encoding="utf-8"
        )
        prepared.rename(platform_root)
    finally:
        if staging.exists():
            shutil.rmtree(staging)
    return cache_root


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=sorted(PLATFORM_DIRS))
    parser.add_argument(
        "--cache-root",
        type=Path,
        default=Path.home() / ".cache" / "omobench" / "cef",
    )
    args = parser.parse_args()
    platform_key = args.platform or detect_platform()
    cache_root = args.cache_root.expanduser().resolve()
    cache_root.mkdir(parents=True, exist_ok=True, mode=0o700)
    print(prepare(platform_key, cache_root))


if __name__ == "__main__":
    main()
