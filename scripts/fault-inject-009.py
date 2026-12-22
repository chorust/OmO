#!/usr/bin/env python3
"""Exercise worker SIGKILL/restart hygiene with a local WebTile fixture.

The supplied bootstrap config must reference a valid locked DuckDB artifact. The runner gives each
trial an isolated data directory, bootstraps the real worker, registers a loopback WebTile source,
acquires one tile into its generation arena, sends SIGKILL, and checks SQLite WAL integrity. It then
reaps that generation directory using the same generation-scoped cleanup boundary as the host.
This verifies worker/cache crash behavior and the cleanup target; it does not replace the app-level
supervisor crash/restart test.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import BinaryIO

PROTOCOL_VERSION = 1


def png_1x1() -> bytes:
    def chunk(kind: bytes, payload: bytes) -> bytes:
        return (struct.pack(">I", len(payload)) + kind + payload
                + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF))

    header = struct.pack(">IIBBBBB", 1, 1, 8, 6, 0, 0, 0)
    pixels = zlib.compress(b"\x00\x34\x8a\xc1\xff")
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", pixels) + chunk(b"IEND", b"")


class TileHandler(BaseHTTPRequestHandler):
    tile = png_1x1()

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        if self.path != "/0/0/0.png":
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "image/png")
        self.send_header("Cache-Control", "max-age=3600")
        self.send_header("Content-Length", str(len(self.tile)))
        self.end_headers()
        self.wfile.write(self.tile)

    def log_message(self, _format: str, *_args: object) -> None:
        pass


def read_exact(stream: BinaryIO, length: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < length:
        part = stream.read(length - len(chunks))
        if not part:
            raise RuntimeError("worker closed stdout in the middle of a protocol frame")
        chunks.extend(part)
    return bytes(chunks)


def send_frame(stream: BinaryIO, body: dict) -> None:
    payload = json.dumps(body, separators=(",", ":")).encode("utf-8")
    stream.write(struct.pack("<I", len(payload)))
    stream.write(payload)
    stream.flush()


def receive_event(process: subprocess.Popen, timeout: float) -> dict:
    if process.stdout is None:
        raise RuntimeError("worker stdout is unavailable")
    import select

    ready, _, _ = select.select([process.stdout], [], [], timeout)
    if not ready:
        raise TimeoutError(f"worker did not emit an event within {timeout:g}s")
    length = struct.unpack("<I", read_exact(process.stdout, 4))[0]
    if length > 16 * 1024 * 1024:
        raise RuntimeError(f"worker emitted oversized frame ({length} bytes)")
    return json.loads(read_exact(process.stdout, length))


def wait_for(process: subprocess.Popen, request_id: int, expected: set[str], timeout: float) -> dict:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"worker exited early with status {process.returncode}")
        event = receive_event(process, max(0.01, deadline - time.monotonic()))
        if event.get("request_id") != request_id:
            continue
        kind = event.get("kind")
        if kind == "failed":
            raise RuntimeError(f"worker request {request_id} failed: {event.get('body')}")
        if kind in expected:
            return event
    raise TimeoutError(f"worker request {request_id} did not complete")


def envelope(generation: int, request_id: int, kind: str, body: dict, job_id: int = 1) -> dict:
    return {
        "v": PROTOCOL_VERSION,
        "worker_generation": generation,
        "job_id": job_id,
        "request_id": request_id,
        "kind": kind,
        "body": body,
    }


def start_worker(worker: Path, config: dict, generation: int, stderr_path: Path) -> subprocess.Popen:
    process = subprocess.Popen(
        [str(worker)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=stderr_path.open("wb"),
        bufsize=0,
    )
    assert process.stdin is not None
    send_frame(process.stdin, envelope(generation, 0, "hello", {"bootstrap_config": config}, 0))
    event = wait_for(process, 0, {"ready"}, 120.0)
    if "error" in event.get("body", {}):
        raise RuntimeError(f"worker bootstrap failed: {event['body']['error']}")
    return process


def stop_worker(process: subprocess.Popen) -> None:
    if process.poll() is None:
        os.kill(process.pid, signal.SIGKILL)
    process.wait(timeout=10)
    if process.returncode not in (-signal.SIGKILL, 128 + signal.SIGKILL):
        raise RuntimeError(f"expected SIGKILL exit, got {process.returncode}")
    if process.stdin:
        process.stdin.close()
    if process.stdout:
        process.stdout.close()


def assert_cache_integrity(cache_path: Path) -> None:
    if not cache_path.is_file():
        raise RuntimeError(f"tile cache was not created: {cache_path}")
    with sqlite3.connect(cache_path, timeout=10) as db:
        integrity = db.execute("PRAGMA integrity_check").fetchone()[0]
        journal_mode = db.execute("PRAGMA journal_mode").fetchone()[0]
    if integrity != "ok":
        raise RuntimeError(f"tile cache integrity_check returned {integrity!r}")
    if journal_mode.lower() != "wal":
        raise RuntimeError(f"tile cache journal mode is {journal_mode!r}, expected 'wal'")


def run_trial(
    worker: Path, config: dict, root: Path, generation: int, tile_url: str, timeout: float
) -> None:
    data_dir = Path(config["data_dir"])
    result_dir = data_dir / "results" / f"g{generation}"
    stderr_path = root / f"worker-g{generation}.stderr"
    process = start_worker(worker, config, generation, stderr_path)
    try:
        assert process.stdin is not None
        send_frame(process.stdin, envelope(generation, 1, "source_register", {
            "source_id": "fault-inject-tile",
            "spec": {
                "kind": "web_tile",
                "url_template": tile_url,
                "scheme": "xyz",
                "auth_profile": None,
                "min_zoom": 0,
                "max_zoom": 0,
                "decoder": {"kind": "display_only"},
            },
        }))
        wait_for(process, 1, {"result"}, timeout)
        send_frame(process.stdin, envelope(generation, 2, "block_acquire", {
            "source_id": "fault-inject-tile",
            "transport": "arena_slice",
            "bbox": {"lat_min": -85.0, "lat_max": 85.0, "lon_spans": [[-180.0, 180.0]]},
            "zoom": 0,
            "tiles": [{"z": 0, "x": 0, "y": 0}],
        }))
        event = wait_for(process, 2, {"result"}, timeout)
        blocks = event.get("body", {}).get("blocks", [])
        if len(blocks) != 1:
            raise RuntimeError(f"block acquisition returned {len(blocks)} blocks")
        transport = blocks[0].get("transport", {})
        if transport.get("kind") != "arena_slice":
            raise RuntimeError("worker did not publish the tile through ArenaSlice")
        arena = Path(transport["arena_path"])
        if not arena.is_file() or arena.parent != result_dir:
            raise RuntimeError(f"unexpected or missing block arena path: {arena}")
        stop_worker(process)
        process = None

        # Mirror the host's generation-scoped reap boundary after the real worker is SIGKILLed.
        if result_dir.exists():
            shutil.rmtree(result_dir)
        if list((data_dir / "results").rglob("*.arena")):
            raise RuntimeError("stale block arena remained after generation cleanup")
        assert_cache_integrity(data_dir / "cache" / "tile_cache.sqlite")
    finally:
        if process is not None:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=10)
            if process.stdin:
                process.stdin.close()
            if process.stdout:
                process.stdout.close()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", required=True, type=Path, help="path to the omo-worker executable")
    parser.add_argument("--bootstrap-config", required=True, type=Path,
                        help="valid worker BootstrapConfig JSON with a pinned artifact")
    parser.add_argument("--trials", type=int, default=30, help="number of SIGKILL/restart trials (minimum 30)")
    parser.add_argument("--timeout", type=float, default=30.0, help="per-request timeout in seconds")
    parser.add_argument("--keep-work-dir", type=Path, help="retain trial data under this directory")
    args = parser.parse_args()
    if args.trials < 30:
        parser.error("--trials must be at least 30")
    worker = args.worker.resolve()
    if not worker.is_file():
        parser.error(f"worker executable does not exist: {worker}")
    try:
        config = json.loads(args.bootstrap_config.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        parser.error(f"could not read bootstrap config: {error}")
    if not isinstance(config, dict):
        parser.error("bootstrap config must be a JSON object")

    server = ThreadingHTTPServer(("127.0.0.1", 0), TileHandler)
    server_thread = threading.Thread(target=server.serve_forever, daemon=True)
    server_thread.start()
    tile_url = f"http://127.0.0.1:{server.server_port}/{{z}}/{{x}}/{{y}}.png"
    try:
        if args.keep_work_dir:
            output_root = args.keep_work_dir.resolve()
            output_root.mkdir(parents=True, exist_ok=True)
            root = output_root / f"run-{time.time_ns()}"
            root.mkdir()
            run_trials(worker, config, root, tile_url, args.trials, args.timeout)
        else:
            with tempfile.TemporaryDirectory(prefix="omo-009-fault-") as temporary:
                run_trials(worker, config, Path(temporary), tile_url, args.trials, args.timeout)
    except Exception as error:
        print(f"fault injection failed: {error}", file=sys.stderr)
        return 1
    finally:
        server.shutdown()
        server.server_close()
        server_thread.join(timeout=5)
    print(f"completed {args.trials} worker SIGKILL/restart trials; cache WAL integrity passed")
    return 0


def run_trials(
    worker: Path, base_config: dict, root: Path, tile_url: str, trials: int, timeout: float
) -> None:
    # Each trial uses one isolated data root while reusing the same WAL database across worker restarts.
    data_dir = root / "data"
    ext_cache_dir = root / "ext-cache"
    data_dir.mkdir(parents=True, exist_ok=True)
    ext_cache_dir.mkdir(parents=True, exist_ok=True)
    config = dict(base_config)
    config["data_dir"] = str(data_dir)
    config["ext_cache_dir"] = str(ext_cache_dir)
    if "artifact_path" not in config or "fixture_path" not in config or "artifact" not in config:
        raise RuntimeError("bootstrap config must include artifact_path, fixture_path, and artifact")
    for generation in range(1, trials + 1):
        run_trial(worker, config, root, generation, tile_url, timeout)
        print(f"trial {generation}/{trials}: SIGKILL, generation reap, WAL integrity ok")


if __name__ == "__main__":
    raise SystemExit(main())
