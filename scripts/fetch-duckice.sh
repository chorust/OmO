#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "Usage: $0 <github-release-unsigned> <linux_arm64> [dest_dir]" >&2
  exit 2
}

[[ $# -ge 2 && $# -le 3 ]] || usage
channel="$1"
platform="$2"
dest_dir="${3:-}"

case "$channel" in
  github-release-unsigned) ;;
  *) usage ;;
esac
case "$platform" in
  linux_arm64) ;;
  *) usage ;;
esac

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "$script_dir/.." && pwd)"
lock_file="$repo_root/artifacts/duckice.lock.json"

work_dir="$(mktemp -d "${TMPDIR:-/tmp}/omo-duckice-fetch.XXXXXX")"
trap 'rm -rf "$work_dir"' EXIT

python3 - "$channel" "$platform" "$lock_file" "$work_dir" "$dest_dir" <<'PY'
import gzip
import hashlib
import json
import shutil
import sys
import urllib.request
from pathlib import Path

channel, platform, lock_path, work_dir, dest_dir = sys.argv[1:]
lock = json.loads(Path(lock_path).read_text())
entry = next(
    (
        item
        for item in lock["entries"]
        if item["extension"] == "duckice"
        and item["channel"] == channel
        and item["duckdb_version"] == "v2.0.0"
        and item["platform"] == platform
    ),
    None,
)
if entry is None:
    raise SystemExit(f"no pinned duckice lock entry for {channel}/{platform}")

url = entry["source"]["url"]
filename = entry["file"]
target = Path(work_dir) / filename
req = urllib.request.Request(url, headers={"User-Agent": "omobench-fetch-duckice/1"})
with urllib.request.urlopen(req, timeout=120) as resp:
    compressed = resp.read()

if len(compressed) != entry["size"]:
    raise SystemExit(f"compressed size mismatch: expected {entry['size']}, got {len(compressed)}")
actual_sha = hashlib.sha256(compressed).hexdigest()
if actual_sha != entry["sha256"]:
    raise SystemExit(f"compressed sha256 mismatch: expected {entry['sha256']}, got {actual_sha}")

decompressed = gzip.decompress(compressed)
if len(decompressed) != entry["size_decompressed"]:
    raise SystemExit(
        f"decompressed size mismatch: expected {entry['size_decompressed']}, got {len(decompressed)}"
    )
actual_decomp_sha = hashlib.sha256(decompressed).hexdigest()
if actual_decomp_sha != entry["sha256_decompressed"]:
    raise SystemExit(
        f"decompressed sha256 mismatch: expected {entry['sha256_decompressed']}, got {actual_decomp_sha}"
    )

target.write_bytes(compressed)
if dest_dir:
    out_dir = Path(dest_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    out_path = out_dir / filename
    shutil.copy2(target, out_path)
    print(out_path)
else:
    print(json.dumps(entry, indent=2))
PY
