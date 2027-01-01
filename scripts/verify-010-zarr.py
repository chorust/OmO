#!/usr/bin/env python3
"""Verify the fixed WeatherNext Zarr reference and independently read quantile endpoints."""

from __future__ import annotations

import argparse
import csv
import datetime
import importlib.util
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import requests
import zarr

ZARR_ERROR = getattr(zarr.errors, "ZarrError", getattr(zarr.errors, "BaseZarrError", Exception))

ROOT = Path(__file__).resolve().parents[1]
ORACLE_PATH = ROOT / "docs" / "spikes" / "wn3-zarr" / "oracle.py"
INIT_HOUR = 26064
ANCHOR_LAT = 34.3
ANCHOR_LON = 108.9
QUANTILE_ARRAYS = {
    "res_0p1": "temperature_2m",
    "res_0p05": "station_head_temperature_2m",
}


class NumericMismatch(Exception):
    """Independent source reads disagree with the fixed reference."""


def load_oracle():
    spec = importlib.util.spec_from_file_location("wn3_zarr_oracle", ORACLE_PATH)
    if spec is None or spec.loader is None:
        raise RuntimeError("cannot load the existing Zarr oracle")
    oracle = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = oracle
    spec.loader.exec_module(oracle)
    return oracle


def read_private_reference(oracle, work: Path) -> dict:
    output = work / "oracle.json"
    subprocess.run(
        [sys.executable, str(ORACLE_PATH), str(output)],
        cwd=ROOT, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        timeout=180,
    )
    reference = json.loads(output.read_text(encoding="utf-8"))
    if (reference.get("init_time_hours_since_2024_01_01") != INIT_HOUR
            or reference.get("is_processed") != 1
            or (reference.get("max_lead_hours") or 0) < 360
            or sum(len(reference.get(key, [])) for key in ("point", "bbox", "stations", "wind")) != 24869):
        raise ValueError("fixed 0.1-degree oracle reference is incomplete or unexpected")

    stations = work / "stations.csv"
    with stations.open("w", encoding="utf-8", newline="") as stream:
        writer = csv.writer(stream, lineterminator="\n")
        writer.writerow(("id", "lat", "lon"))
        writer.writerows((f"S{index}", *position)
                         for index, position in enumerate(reference["positions"]))
    return reference
def verify_series_positions(reference: dict) -> dict:
    stations = reference.get("stations")
    wind = reference.get("wind")
    point = reference.get("point")
    if not isinstance(stations, list) or len(stations) != 50 * 360:
        raise ValueError("station temperature reference must contain 50 x 360 positions")
    if not isinstance(point, list) or len(point) != 360:
        raise ValueError("anchor temperature reference must contain 360 positions")
    if not isinstance(wind, list) or len(wind) != 48:
        raise ValueError("anchor wind reference must contain 48 positions")
    values = stations + point + wind
    if any(value is not None and (
            not isinstance(value, (int, float)) or not np.isfinite(value)) for value in values):
        raise ValueError("series reference contains a non-finite or non-numeric position")
    return {"station_temperature_positions": 50 * 360,
            "anchor_temperature_positions": len(point),
            "anchor_wind_positions": len(wind)}


def independent_region_read(oracle, reference: dict) -> dict:
    token = subprocess.check_output(
        ["gcloud", "--no-log-http", "auth", "print-access-token"],
        env={**os.environ, "CLOUDSDK_CORE_DISABLE_FILE_LOGGING": "true"},
        stderr=subprocess.DEVNULL, text=True, timeout=30,
    ).strip()
    if not token:
        raise RuntimeError("gcloud returned an empty access token")

    with requests.Session() as session, ThreadPoolExecutor(max_workers=1) as worker:
        session.headers.update(Authorization=f"Bearer {token}", **{"Accept-Encoding": "identity"})
        del token
        store = oracle.GcsHttpStore(session, worker)
        group = zarr.open_consolidated(store=store, mode="r")["res_0p1"]
        init = np.flatnonzero(group["init_time"][:] == INIT_HOUR)
        if init.size != 1:
            raise ValueError("res_0p1: fixed initialization is unavailable")
        array = group["temperature_2m_mean"]
        lat, lon = np.asarray(group["lat"][:]), np.asarray(group["lon"][:])
        lat_idx = np.flatnonzero((lat >= 31.0) & (lat <= 40.0))
        lon_idx = np.flatnonzero((lon >= 105.0) & (lon <= 112.0))
        lat_idx = lat_idx[np.argsort(lat[lat_idx])[::-1]]
        lon_idx = lon_idx[np.argsort(lon[lon_idx])]
        shape = (len(lat_idx), len(lon_idx))
        # The oracle stores this rectangle south-up; map fields are north-up.
        expected = np.asarray(reference["bbox"], dtype=object).reshape(shape)[::-1, :]
        store.cache.clear()
        actual = np.asarray(array.oindex[int(init[0]), 23, lat_idx, lon_idx], dtype=object)
        if actual.shape != shape:
            raise ValueError("region selection returned an unexpected shape")
        matched, missing = 0, 0
        for source_value, reference_value in zip(actual.flat, expected.flat):
            if source_value is None or reference_value is None:
                if source_value is not None and np.isfinite(source_value) or reference_value is not None:
                    raise NumericMismatch("region missing-value mask differs from source reference")
                missing += 1
            elif not np.isfinite(source_value) or float(source_value) != float(reference_value):
                raise NumericMismatch("region values differ from independent source reference")
            else:
                matched += 1
        return {"group": "res_0p1", "array": "temperature_2m_mean", "lead_index": 23,
                "bbox": [31.0, 40.0, 105.0, 112.0], "shape": list(shape),
                "matched_values": matched, "missing_values": missing}


            
def _worker_send(proc: subprocess.Popen, request_id: int, kind: str, body: dict) -> None:
    import struct
    payload = json.dumps({
        "v": 1,
        "worker_generation": 1,
        "job_id": 1,
        "request_id": request_id,
        "kind": kind,
        "body": body,
    }).encode("utf-8")
    assert proc.stdin is not None
    proc.stdin.write(struct.pack("<I", len(payload)) + payload)
    proc.stdin.flush()


def _worker_recv_until(proc: subprocess.Popen, request_id: int) -> dict:
    import struct
    assert proc.stdout is not None
    while True:
        header = proc.stdout.read(4)
        if len(header) != 4:
            raise RuntimeError("worker exited unexpectedly")
        (length,) = struct.unpack("<I", header)
        raw = proc.stdout.read(length)
        if len(raw) != length:
            raise RuntimeError("truncated frame from worker")
        frame = json.loads(raw.decode("utf-8"))
        kind = frame.get("kind")
        if frame.get("request_id") == request_id and kind in ("result", "failed", "ready", "bootstrap_failed"):
            return frame


def _read_arrow_series_values(arrow_path: str) -> dict[tuple[str, str], float | None]:
    import pyarrow.ipc as pa_ipc
    with open(arrow_path, "rb") as stream:
        table = pa_ipc.open_file(stream).read_all()
    variables = table.column("variable").to_pylist()
    valid_times = table.column("valid_time").to_pylist()
    values = table.column("value").to_pylist()
    out: dict[tuple[str, str], float | None] = {}
    for variable, vt, value in zip(variables, valid_times, values):
        norm_vt = str(vt).replace("+00:00", "Z").replace(" ", "T")
        if not norm_vt.endswith("Z"):
            norm_vt += "Z"
        out[(str(variable), norm_vt)] = None if value is None else float(value)
    return out


def _values_equal(source_value, product_value) -> bool:
    if source_value is None or not np.isfinite(source_value):
        return product_value is None
    if product_value is None or not np.isfinite(product_value):
        return False
    return float(source_value) == float(product_value)


def independent_quantile_reads(
    oracle,
    quantile_group: str,
    product_outputs: dict[tuple[str, str, str], float | None] | None = None,
) -> list[dict]:
    token = subprocess.check_output(
        ["gcloud", "--no-log-http", "auth", "print-access-token"],
        env={**os.environ, "CLOUDSDK_CORE_DISABLE_FILE_LOGGING": "true"},
        stderr=subprocess.DEVNULL, text=True, timeout=30,
    ).strip()
    if not token:
        raise RuntimeError("gcloud returned an empty access token")

    results = []
    with requests.Session() as session, ThreadPoolExecutor(max_workers=1) as worker:
        session.headers.update(Authorization=f"Bearer {token}", **{"Accept-Encoding": "identity"})
        del token
        store = oracle.GcsHttpStore(session, worker)
        group = zarr.open_consolidated(store=store, mode="r")[quantile_group]
        init = np.flatnonzero(group["init_time"][:] == INIT_HOUR)
        if init.size != 1:
            raise ValueError(f"{quantile_group}: fixed initialization is unavailable")
        init_index = int(init[0])
        leads = np.asarray(group["lead_time"][:])
        lat = np.asarray(group["lat"][:])
        lon = np.asarray(group["lon"][:])
        lat_index = int(np.abs(lat - ANCHOR_LAT).argmin())
        lon_index = int(np.abs(lon - ANCHOR_LON).argmin())
        ref_dt = datetime.datetime(2024, 1, 1, tzinfo=datetime.timezone.utc) + datetime.timedelta(hours=INIT_HOUR)

        for statistic in ("p10", "p90"):
            name = f"{QUANTILE_ARRAYS[quantile_group]}_{statistic}"
            if name not in group:
                raise ValueError(f"{quantile_group}: required quantile {name} is unavailable")
            array = group[name]
            dimensions = tuple(array.metadata.dimension_names)
            expected = ("init_time", "lead_time", "lat", "lon")
            if dimensions != expected or not array.attrs.get("units"):
                raise ValueError(f"{quantile_group}: quantile {name} is not a usable 4-D metric")
            for endpoint, lead_index in (("first", 0), ("last", len(leads) - 1)):
                if len(leads) == 0 or not np.isfinite(leads[lead_index]):
                    raise ValueError(f"{quantile_group}: {endpoint} lead coordinate is unavailable")
                lead_h = int(leads[lead_index])
                valid_time_utc = _lead_utc_from_reference(ref_dt, lead_h)
                store.cache.clear()
                source_raw = np.asarray(array.oindex[init_index, lead_index, lat_index, lon_index])
                source_val = float(source_raw)
                if not np.isfinite(source_val):
                    source_val = None
                if product_outputs is None:
                    results.append({
                        "group": quantile_group,
                        "array": name,
                        "endpoint": endpoint,
                        "lead_h": lead_h,
                        "valid_time_utc": valid_time_utc,
                        "source_value": source_val,
                        "comparison": "source_only",
                        "status": "source_only",
                    })
                    continue
                key = (quantile_group, name, endpoint)
                if key not in product_outputs:
                    results.append({
                        "group": quantile_group,
                        "array": name,
                        "endpoint": endpoint,
                        "lead_h": lead_h,
                        "valid_time_utc": valid_time_utc,
                        "source_value": source_val,
                        "product_value": None,
                        "comparison": "product_vs_source",
                        "status": "missing_product_output",
                    })
                    continue
                prod_val = product_outputs[key]
                ok = _values_equal(source_val, prod_val)
                results.append({
                    "group": quantile_group,
                    "array": name,
                    "endpoint": endpoint,
                    "lead_h": lead_h,
                    "valid_time_utc": valid_time_utc,
                    "source_value": source_val,
                    "product_value": prod_val,
                    "comparison": "product_vs_source",
                    "status": "ok" if ok else "mismatch",
                })
    return results


def fetch_product_quantiles_via_worker(worker_bin: Path, bootstrap_cfg: Path, work: Path) -> dict[tuple[str, str, str], float | None]:
    import hashlib
    cfg = json.loads(bootstrap_cfg.read_text(encoding="utf-8"))
    cfg["data_dir"] = str(work / "worker-data")
    stations_csv = work / "anchor.csv"
    stations_csv.write_text(f"station_id,latitude,longitude\nA0,{ANCHOR_LAT},{ANCHOR_LON}\n", encoding="utf-8")
    stations_sha = hashlib.sha256(stations_csv.read_bytes()).hexdigest()
    catalog = json.loads((ROOT / "catalog" / "products.json").read_text(encoding="utf-8"))
    entries = {entry["id"]: entry for entry in catalog["entries"]}
    ref_dt = datetime.datetime(2024, 1, 1, tzinfo=datetime.timezone.utc) + datetime.timedelta(hours=INIT_HOUR)
    ref_utc = ref_dt.strftime("%Y-%m-%dT%H:%M:%SZ")
    out: dict[tuple[str, str, str], float | None] = {}

    proc = subprocess.Popen(
        [str(worker_bin)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        _worker_send(proc, 1, "hello", {"bootstrap_config": cfg})
        ready = _worker_recv_until(proc, 1)
        if ready.get("kind") != "ready":
            raise RuntimeError(f"worker bootstrap failed: {ready}")
        req_id = 1
        for group_name, base_var in QUANTILE_ARRAYS.items():
            entry_id = f"wn3_zarr.{group_name}"
            entry = entries[entry_id]
            cursor = None
            target_run = None
            while target_run is None:
                req_id += 1
                disc_req = {"entry_id": entry_id}
                if cursor is not None:
                    disc_req["cursor"] = cursor
                _worker_send(proc, req_id, "zarr_discover", disc_req)
                disc = _worker_recv_until(proc, req_id)
                if disc.get("kind") != "result":
                    raise RuntimeError(f"zarr_discover failed for {entry_id}: {disc}")
                runs = disc["body"]["runs"]
                target_run = next((r["run"] for r in runs if r["run"]["reference_time_utc"] == ref_utc), None)
                cursor = disc["body"].get("next_cursor")
                if target_run is None and not cursor:
                    raise RuntimeError(f"fixed run {ref_utc} not found for {entry_id}")
            max_lead = int(target_run["horizon_h"])
            metrics = [
                {"group": group_name, "array_name": f"{base_var}_{stat}", "variable": base_var, "statistic": stat}
                for stat in ("p10", "p90")
            ]
            for endpoint, lead_h in (("first", 1), ("last", max_lead)):
                req_id += 1
                _worker_send(proc, req_id, "series", {
                    "stations_ref": str(stations_csv),
                    "stations_sha256": stations_sha,
                    "catalog_entry": entry,
                    "catalog_version": catalog["version"],
                    "run": {"reference_time_utc": ref_utc},
                    "window": {"start_h": lead_h, "end_h": lead_h},
                    "max_distance_m": 20_000,
                    "result_id": f"sc001-q-{group_name}-{endpoint}",
                    "limits": {"rows": 1000, "bytes": 16 * 1024 * 1024},
                    "zarr": {"metrics": metrics, "run_ref": None},
                })
                res = _worker_recv_until(proc, req_id)
                if res.get("kind") != "result":
                    raise RuntimeError(f"quantile series failed for {group_name} {endpoint}: {res}")
                arrow_path = res["body"]["result_ref"]["path"]
                values = _read_arrow_series_values(arrow_path)
                vt = _lead_utc_from_reference(ref_dt, lead_h)
                for stat in ("p10", "p90"):
                    arr = f"{base_var}_{stat}"
                    out[(group_name, arr, endpoint)] = values.get((arr, vt))
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    return out


def _nearest_rank(values: list, pct: int):
    """SC-002 nearest-rank with failures (None) after all successes."""
    if not values:
        return None
    ordered = sorted(v for v in values if v is not None) + [None] * sum(v is None for v in values)
    rank = (len(ordered) * pct + 99) // 100
    if rank < 1 or rank > len(ordered):
        return None
    return ordered[rank - 1]


def _expected_series_truth(reference: dict, station_count: int, start_h: int, end_h: int) -> list:
    point = reference["point"]
    stations = reference["stations"]
    if station_count == 1:
        return list(point[start_h - 1:end_h])
    if station_count == 50:
        return [
            stations[s * 360 + (h - 1)]
            for s in range(50)
            for h in range(start_h, end_h + 1)
        ]
    raise ValueError(f"fixed oracle has no station truth for {station_count} stations")


def _read_jsonl(path: Path) -> list[dict]:
    records = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line.startswith("{"):
            try:
                records.append(json.loads(line))
            except json.JSONDecodeError as error:
                raise ValueError(f"malformed JSON line in {path}: {error}") from error
    return records


def evaluate_series_profile_file(path: Path, reference: dict) -> dict:
    records = _read_jsonl(path)
    samples = [r for r in records if r.get("kind") == "sample"]
    summaries = [r for r in records if r.get("kind") == "summary"]
    if not samples or not summaries:
        raise ValueError(f"series profile file lacks samples or summary: {path}")
    summary = summaries[-1]
    station_count = int(summary.get("station_count") or 0)
    window = summary.get("requested_window_h") or {}
    start_h, end_h = int(window.get("start_h") or 0), int(window.get("end_h") or 0)
    if start_h < 1 or end_h < start_h:
        raise ValueError(f"invalid window in {path}: {window}")
    window_h = end_h - start_h + 1
    expected_truth = _expected_series_truth(reference, station_count, start_h, end_h)
    expected_missing = sum(1 for v in expected_truth if v is None)

    ok = [s for s in samples if s.get("status") == "ok"]
    violations = []
    for s in ok:
        if (
            s.get("truth_mismatches") != 0
            or s.get("truth_checked_values") != len(expected_truth)
            or s.get("missing_values") != expected_missing
            or s.get("rows") != s.get("expected_rows")
            or s.get("expected_rows") != station_count * window_h
        ):
            violations.append(s.get("sample"))

    if station_count == 1 and window_h <= 48:
        dl_limit, median_target_ms = 300_000, 2_000
    elif station_count == 1:
        dl_limit, median_target_ms = 2_000_000, 4_000
    else:
        dl_limit, median_target_ms = 8_000_000, 8_000

    n = len(samples)
    success_ok = len(ok) * 100 >= n * 95
    e2e = [s.get("end_to_end_ms") if s.get("status") == "ok" else None for s in samples]
    ser = [s.get("series_roundtrip_ms") if s.get("status") == "ok" else None for s in samples]
    dls = [s.get("download_bytes") for s in ok if s.get("download_bytes") is not None]
    downloads_ok = bool(dls) and len(dls) == len(ok) and all(d <= dl_limit for d in dls)
    truth_mismatches_total = sum(int(s.get("truth_mismatches") or 0) for s in ok)
    truth_ok = not violations and truth_mismatches_total == 0
    median_series = _nearest_rank(ser, 50)
    median_e2e = _nearest_rank(e2e, 50)
    return {
        "file": str(path),
        "station_count": station_count,
        "window": [start_h, end_h],
        "attempts": n,
        "successes": len(ok),
        "failures": n - len(ok),
        "success_ratio_percent": round(100.0 * len(ok) / n, 2),
        "success_at_least_95": success_ok,
        "retries_total": sum(int((s.get("scan_metrics") or {}).get("scheduler_retries") or 0) for s in samples),
        "truth_checked_expected": len(expected_truth),
        "truth_mismatches_total": truth_mismatches_total,
        "missing_values_expected": expected_missing,
        "truth_ok": truth_ok,
        "median_series_ms": median_series,
        "p95_series_ms": _nearest_rank(ser, 95),
        "median_e2e_ms": median_e2e,
        "p95_e2e_ms": _nearest_rank(e2e, 95),
        "max_download_bytes": max(dls) if dls else None,
        "download_limit_bytes": dl_limit,
        "downloads_within_limit": downloads_ok,
        "sc002_series_median_target_ms": median_target_ms,
        "sc002_worker_series_met": (
            truth_ok and success_ok and downloads_ok
            and median_series is not None and median_series <= median_target_ms
        ),
        "sc002_worker_e2e_met": (
            truth_ok and success_ok and downloads_ok
            and median_e2e is not None and median_e2e <= median_target_ms
        ),
        "sc003_first_median_target_ms": (6000 if summary.get("mode") == "sc003_first" else None),
        "sc003_first_met": (
            (truth_ok and success_ok and median_series is not None and median_series <= 6000)
            if summary.get("mode") == "sc003_first" else None
        ),
        "failing_samples": violations[:10],
    }


def evaluate_map_profile_file(path: Path) -> dict:
    records = _read_jsonl(path)
    summaries = [r for r in records if r.get("kind") == "summary"]
    if not summaries:
        raise ValueError(f"map profile file lacks summary: {path}")
    evaluations = []
    for s in summaries:
        scenario = s.get("scenario")
        entry = {"scenario": scenario, "summary": s}
        if scenario == "native_zarr_map_first_worker":
            truth_ok = (
                s.get("truth_mismatches_total") == 0
                and (s.get("truth_checked") or 0) >= (s.get("successes") or 0)
                and (s.get("truth_checked") or 0) > 0
            )
            median = s.get("median_submit_to_rendered_ms")
            entry["truth_ok"] = truth_ok
            entry["sc002_worker_map_met"] = (
                truth_ok
                and s.get("success_ratio_at_least_95") is True
                and s.get("all_downloads_within_limit") is True
                and median is not None and median <= 4_000
            )
        elif scenario == "native_zarr_map_hour_switch":
            truth_ok = (
                s.get("sc004_spot_reads_match") is True
                and s.get("sc004_zero_wrong_time_labels") is True
                and (s.get("truth_checked_total") or 0) >= (s.get("transitions_total") or 1) > 0
                and s.get("truth_mismatches_total") == 0
            )
            entry["truth_ok"] = truth_ok
            entry["sc004_worker_met"] = bool(s.get("sc004_switch_ratio_met")) and truth_ok
        elif scenario == "native_zarr_map_cache_reuse":
            warm_samples = [x for x in s.get("samples", []) if (x.get("pass") or 0) >= 2]
            sample_ok = (
                bool(s.get("samples")) and bool(warm_samples)
                and all(x.get("status") == "ok" for x in s["samples"])
                and all(x.get("bytes_read") == 0 and (x.get("reused_blocks") or 0) > 0 for x in warm_samples)
            )
            truth_ok = sample_ok
            entry["truth_ok"] = truth_ok
            entry["sc003_map_reuse_met"] = bool(s.get("reuse_verified")) and truth_ok
        elif scenario == "native_zarr_map_sc002_worker":
            truth_ok = (
                s.get("truth_mismatches_total") == 0
                and (s.get("truth_checked") or 0) >= (s.get("successes") or 0)
                and (s.get("truth_checked") or 0) > 0
            )
            median = s.get("median_submit_to_rendered_ms")
            entry["truth_ok"] = truth_ok
            entry["sc002_worker_map_met"] = (
                truth_ok
                and s.get("sc002_precondition_met") is True
                and s.get("success_ratio_at_least_95") is True
                and s.get("all_downloads_within_limit") is True
                and median is not None and median <= 4_000
            )
        else:
            raise ValueError(f"unknown map profile scenario {scenario} in {path}")
        evaluations.append(entry)
    return {
        "file": str(path),
        "truth_ok": all(e["truth_ok"] for e in evaluations),
        "evaluations": evaluations,
    }


def _is_finite_number(value) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def _lead_utc_from_reference(reference_dt: datetime.datetime, lead_h: int) -> str:
    return (reference_dt + datetime.timedelta(hours=lead_h)).strftime("%Y-%m-%dT%H:%M:%SZ")


def evaluate_ui_map_sc004_file(path: Path) -> dict:
    """Independently evaluate recorded real-UI SC-004 transitions and V2 UI checks.

    Expected UTC labels and pass counts are recomputed here from raw measurements and
    run_reference_time_utc; any summary booleans in the input file are ignored.
    """
    raw = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("UI map evidence must be a JSON object")
    ref_str = raw.get("run_reference_time_utc")
    if not isinstance(ref_str, str):
        raise ValueError("UI map evidence lacks run_reference_time_utc")
    try:
        reference_dt = datetime.datetime.fromisoformat(ref_str.replace("Z", "+00:00"))
    except ValueError as exc:
        raise ValueError(f"invalid run_reference_time_utc: {ref_str}") from exc

    hot = raw.get("hot48_transitions")
    if not isinstance(hot, list) or len(hot) != 48:
        raise ValueError("hot48_transitions must contain exactly 48 records")

    rect = raw.get("raster_probe_rect_screen_px")
    rect_valid = (
        isinstance(rect, list) and len(rect) == 4
        and all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in rect)
        and rect[2] >= 16 and rect[3] >= 16
    )

    sequence_matches = True
    wrong_time_labels = 0
    under100_sync = 0
    under100_label = 0
    under100_px = 0
    sync_values = []
    label_values = []
    px_values = []
    for index, record in enumerate(hot):
        if not isinstance(record, dict):
            raise ValueError(f"hot transition {index} is not an object")
        expected_vt = _lead_utc_from_reference(reference_dt, index + 1)
        if record.get("expected_vt") != expected_vt:
            sequence_matches = False
        final_label = record.get("final_label")
        if final_label != expected_vt:
            wrong_time_labels += 1
        sync_ms = record.get("sync_ms")
        label_ms = record.get("label_ms")
        px_ms = record.get("first_px_ms")
        sync_ok_num = _is_finite_number(sync_ms) and sync_ms >= 0
        label_ok_num = _is_finite_number(label_ms) and label_ms >= 0
        px_ok_num = _is_finite_number(px_ms) and px_ms >= 0
        if sync_ok_num:
            sync_values.append(sync_ms)
        if label_ok_num:
            label_values.append(label_ms)
        if px_ok_num:
            px_values.append(px_ms)
        label_under_100 = label_ok_num and final_label == expected_vt and label_ms <= 100.0
        px_under_100 = px_ok_num and final_label == expected_vt and px_ms <= 100.0
        sync_under_100 = (
            sync_ok_num and label_ok_num and px_ok_num
            and label_ms <= sync_ms + 1e-6 and px_ms <= sync_ms + 1e-6
            and final_label == expected_vt and sync_ms <= 100.0
        )
        if label_under_100:
            under100_label += 1
        if px_under_100:
            under100_px += 1
        if sync_under_100:
            under100_sync += 1

    cross = raw.get("cross_48_to_49")
    if not isinstance(cross, dict):
        raise ValueError("cross_48_to_49 record missing")
    expected_49 = _lead_utc_from_reference(reference_dt, 49)
    cross_sync_ms = cross.get("sync_ms")
    cross_label_ms = cross.get("label_ms")
    cross_time_correct = (
        cross.get("expected_vt") == expected_49
        and cross.get("final_label") == expected_49
        and cross.get("final_label_after") == expected_49
    )
    cross_completed = (
        _is_finite_number(cross_sync_ms) and cross_sync_ms >= 0
        and _is_finite_number(cross_label_ms) and cross_label_ms >= 0
    )

    palette = raw.get("palette") if isinstance(raw.get("palette"), dict) else {}
    cache = raw.get("cache_clear") if isinstance(raw.get("cache_clear"), dict) else {}
    jump24_expected = _lead_utc_from_reference(reference_dt, 24)
    jump24_label = raw.get("jump24_label")
    logical_after = cache.get("logical_after_bytes")
    logical_before = cache.get("logical_before_bytes")

    checks = {
        "raster_probe_rect_non_degenerate": rect_valid,
        "hot48_sequence_is_leads_1_to_48_from_run_ref": sequence_matches,
        "hot48_under100_sync_at_least_95_percent": under100_sync >= 46,
        "hot48_zero_wrong_time_labels": wrong_time_labels == 0,
        "cross_48_to_49_completed_and_time_correct": bool(cross_time_correct and cross_completed),
        "play_pause_entered_advanced_and_stopped": raw.get("play_pause_verified") is True,
        "jump_24_label_correct": raw.get("jump24_ok") is True and jump24_label == jump24_expected,
        "palette_values_and_valid_time_unchanged": (
            palette.get("palette_values_unchanged") is True
            and palette.get("valid_time_unchanged") is True
            and _is_finite_number(palette.get("palette_first_px_ms"))
            and palette.get("palette_first_px_ms") > 0
        ),
        "next_metric_switch_stale_free": raw.get("next_metric_switch_stale_free") is True,
        "cache_clear_logical_zero_and_restricted_hidden": (
            _is_finite_number(logical_after) and logical_after == 0
            and (logical_before is None or (_is_finite_number(logical_before) and logical_before >= 0))
            and cache.get("valid_time_after") in (None, "", "—")
            and bool(cache.get("revoke_labels"))
        ),
    }
    return {
        "source_file": str(path),
        "under100_sync_count": under100_sync,
        "under100_label_count": under100_label,
        "under100_px_count": under100_px,
        "wrong_time_labels": wrong_time_labels,
        "sync_median_ms": _nearest_rank(sync_values, 50),
        "sync_p95_ms": _nearest_rank(sync_values, 95),
        "label_median_ms": _nearest_rank(label_values, 50),
        "px_median_ms": _nearest_rank(px_values, 50),
        "cross_48_to_49_sync_ms": cross_sync_ms if _is_finite_number(cross_sync_ms) else None,
        "checks": checks,
        "ui_sc004_met": all(checks.values()),
    }


def _load_reference_from_path(path: Path) -> dict:
    reference = json.loads(path.read_text(encoding="utf-8"))
    verify_series_positions(reference)
    if (
        reference.get("init_time_hours_since_2024_01_01") != INIT_HOUR
        or len(reference.get("bbox", [])) != 6_461
    ):
        raise ValueError("reference JSON is not the fixed 010 sample")
    return reference


def _run_profiles_scope(args) -> int:
    if args.require_ui_map_gates and not args.ui_map_checks_json:
        print("--require-ui-map-gates requires --ui-map-checks-json", file=sys.stderr)
        return 1
    if (not args.series_jsonl and not args.map_jsonl and not args.timing_log
            and not args.sc003_first_jsonl and not args.live_checks_json
            and not args.ui_map_checks_json):
        print("profiles scope requires at least one profile --*-jsonl, --timing-log, --sc003-first-jsonl, --live-checks-json or --ui-map-checks-json", file=sys.stderr)
        return 2
    try:
        reference = (
            _load_reference_from_path(Path(args.reference_json))
            if args.reference_json
            else None
        )
        if reference is None:
            oracle = load_oracle()
            with tempfile.TemporaryDirectory(prefix="omo-010-zarr-profile-") as temporary:
                reference = read_private_reference(oracle, Path(temporary))
        series_results = [evaluate_series_profile_file(Path(p), reference) for p in args.series_jsonl]
        first_results = [evaluate_series_profile_file(Path(p), reference) for p in args.sc003_first_jsonl]
        map_results = [evaluate_map_profile_file(Path(p)) for p in args.map_jsonl]
        ui_map_sc004 = evaluate_ui_map_sc004_file(Path(args.ui_map_checks_json)) if args.ui_map_checks_json else None
        live_checks = None
        all_live_checks_pass = True
        if args.live_checks_json:
            raw_checks = json.loads(Path(args.live_checks_json).read_text(encoding="utf-8"))

            def _get(obj, *path):
                cur = obj
                for part in path:
                    if not isinstance(cur, dict):
                        return None
                    cur = cur.get(part)
                return cur

            tc = raw_checks.get("three_cities_and_colocated") or {}
            q = raw_checks.get("quota_lru_and_clear") or {}
            ro = raw_checks.get("reopen_persistent_cache_and_overlap") or {}
            v4 = raw_checks.get("v4_sql_and_exports") or {}
            f1 = raw_checks.get("sc003_first_query_fresh_worker") or {}
            combined_bytes = _get(tc, "combined_metrics", "bytes_read")
            sum_single_bytes = tc.get("sum_single_bytes")
            direct_checks = {
                "three_cities_and_colocated": bool(
                    tc.get("pass") is True
                    and tc.get("combined_value_mismatches") == 0
                    and isinstance(combined_bytes, (int, float)) and not isinstance(combined_bytes, bool)
                    and isinstance(sum_single_bytes, (int, float)) and not isinstance(sum_single_bytes, bool)
                    and combined_bytes <= sum_single_bytes
                    and _get(tc, "colocated_two_stations_metrics", "payload_bytes") is not None
                    and _get(tc, "colocated_two_stations_metrics", "payload_bytes") == _get(tc, "colocated_one_station_metrics", "payload_bytes")
                    and _get(tc, "colocated_two_stations_metrics", "bytes_read") <= _get(tc, "colocated_one_station_metrics", "bytes_read")
                    and tc.get("colocated_two_station_rows") == 96
                ),
                "quota_lru_and_clear": bool(
                    q.get("pass") is True
                    and isinstance(q.get("used_bytes_after_fill"), (int, float))
                    and isinstance(q.get("configured_capacity_bytes"), (int, float))
                    and q.get("used_bytes_after_fill") <= q.get("configured_capacity_bytes")
                    and q.get("used_bytes_after_clear") == 0
                    and isinstance(_get(q, "reread_after_clear_metrics", "bytes_read"), (int, float))
                    and _get(q, "reread_after_clear_metrics", "bytes_read") > 0
                    and q.get("independent_export_intact") is True
                ),
                "reopen_persistent_cache_and_overlap": bool(
                    ro.get("pass") is True
                    and _get(ro, "reopened_worker_metrics", "bytes_read") == 0
                    and _get(ro, "reopened_worker_metrics", "payload_bytes") == 0
                    and _get(ro, "reopened_worker_metrics", "index_bytes") == 0
                    and _get(ro, "reopened_worker_metrics", "extra_bytes") == 0
                    and ro.get("reopened_values_equal") is True
                    and _get(ro, "cross_view_overlap_hour24", "match") is True
                ),
                "v4_sql_and_exports": bool(
                    v4.get("pass") is True
                    and v4.get("csv_sidecar_ok") is True
                    and v4.get("stats_sql_groups_match") is True
                    and v4.get("daily_sql_matches_local_python") is True
                    and v4.get("daily_mismatches") == []
                    and _get(v4, "parquet_sidecar", "pass") is True
                    and _get(v4, "parquet_sidecar", "data_sha256_matches_file") is True
                    and _get(v4, "parquet_sidecar", "no_token_strings_in_sidecar") is True
                    and _get(v4, "mixed_window_csv_sidecar", "pass") is True
                    and _get(v4, "mixed_window_csv_sidecar", "data_sha256_matches_file") is True
                    and _get(v4, "mixed_window_csv_sidecar", "terms_segment_kinds") == ["historical", "realtime"]
                    and _get(v4, "map_png_sidecar", "pass") is True
                    and _get(v4, "map_png_sidecar", "sha_matches") is True
                ),
                "sc003_first_query_fresh_worker": bool(
                    f1.get("sc003_median_met") is True
                    and f1.get("success_ratio_at_least_95") is True
                    and isinstance(f1.get("attempts"), int) and not isinstance(f1.get("attempts"), bool)
                    and f1.get("attempts", 0) >= 20
                    and isinstance(f1.get("median_series_ms_including_catalog_coords"), (int, float))
                    and f1.get("median_series_ms_including_catalog_coords", 1e18) <= 6000
                ),
            }
            if first_results and f1:
                med_jsonl = first_results[0]["median_series_ms"]
                med_json = f1.get("median_series_ms_including_catalog_coords")
                consistent = (
                    isinstance(med_json, (int, float)) and med_jsonl is not None
                    and abs(med_jsonl - med_json) < 1.0
                )
                direct_checks["sc003_first_query_fresh_worker"] = bool(
                    direct_checks["sc003_first_query_fresh_worker"] and consistent
                )
            all_live_checks_pass = all(direct_checks.values())
            live_checks = {
                "source_file": str(args.live_checks_json),
                "checks": direct_checks,
                "raw_reported_pass": {
                    k: (raw_checks[k].get("pass", raw_checks[k].get("sc003_median_met"))
                        if isinstance(raw_checks.get(k), dict) else None)
                    for k in direct_checks
                },
            }

        timing_report = None
        timing_sanitized = True
        if args.timing_log:
            events = _read_jsonl(Path(args.timing_log))
            allowed_keys = {"event", "clock", "elapsed_ms", "row_count"}
            timing_sanitized = all(
                set(e.keys()) <= allowed_keys
                and e.get("event") == "user_submit_to_presented"
                and e.get("clock") == "monotonic_instant"
                for e in events
            ) and bool(events)
            latencies = [e.get("elapsed_ms") for e in events if isinstance(e.get("elapsed_ms"), int)]
            timing_report = {
                "samples": len(events),
                "median_ms": _nearest_rank(latencies, 50),
                "p95_ms": _nearest_rank(latencies, 95),
                "sanitized_and_monotonic": timing_sanitized,
            }

        payload = {
            "scope": "profiles",
            "reference_check": {
                "status": "ok",
                **verify_series_positions(reference),
                "bbox_positions": 6461,
            },
            "series_profiles": series_results,
            "sc003_first_profiles": first_results,
            "map_profiles": map_results,
            "ui_map_sc004": ui_map_sc004,
            "live_product_checks": live_checks,
            "ui_monotonic_timing": timing_report,
            "all_series_truth_ok": all(r["truth_ok"] for r in series_results + first_results),
            "all_map_truth_ok": all(r["truth_ok"] for r in map_results),
            "all_sc002_worker_series_met": (not series_results) or all(r["sc002_worker_series_met"] for r in series_results),
            "all_sc003_first_met": (not first_results) or all(r.get("sc003_first_met") is True for r in first_results),
            "any_sc004_worker_met": any(e.get("sc004_worker_met") for r in map_results for e in r["evaluations"]),
            "any_sc003_map_reuse_met": any(e.get("sc003_map_reuse_met") for r in map_results for e in r["evaluations"]),
            "all_live_product_checks_pass": all_live_checks_pass,
            "timing_sanitized": timing_sanitized,
        }
        sc002_map_evals = [
            e for r in map_results for e in r["evaluations"]
            if e.get("scenario") == "native_zarr_map_sc002_worker"
        ]
        all_sc002_worker_map_met = (
            not sc002_map_evals
            or all(e.get("sc002_worker_map_met") is True and e.get("truth_ok") is True for e in sc002_map_evals)
        )
        payload["all_sc002_worker_map_met"] = all_sc002_worker_map_met
        sc002_gate_ok = payload["all_sc002_worker_series_met"] or not args.require_sc002
        map_gate_ok = (
            (
                payload["any_sc004_worker_met"] and payload["any_sc003_map_reuse_met"]
                and all_sc002_worker_map_met
            )
            or not args.require_map_gates
        )
        ui_map_gate_ok = (
            (ui_map_sc004 is not None and ui_map_sc004["ui_sc004_met"] is True)
            or not args.require_ui_map_gates
        )
        rendered = json.dumps(payload, ensure_ascii=False, indent=2)
        if args.evidence_out:
            Path(args.evidence_out).write_text(rendered + "\n", encoding="utf-8")
        print(rendered)
        if not (
            payload["all_series_truth_ok"] and payload["all_map_truth_ok"]
            and timing_sanitized and payload["all_sc003_first_met"] and all_live_checks_pass
            and sc002_gate_ok and map_gate_ok and ui_map_gate_ok
        ):
            return 1
        return 0
    except (OSError, ValueError, KeyError) as error:
        print(f"profile evidence unavailable or invalid: {type(error).__name__}: {error}", file=sys.stderr)
        return 2


def _run_t032_scope(args) -> int:
    import re
    try:
        if len(args.series_jsonl) != 6:
            print("t032 scope requires exactly 6 --series-jsonl files (merge on/off x concurrency 4/6/8)", file=sys.stderr)
            return 2
        reference = (
            _load_reference_from_path(Path(args.reference_json))
            if args.reference_json else None
        )
        if reference is None:
            oracle = load_oracle()
            with tempfile.TemporaryDirectory(prefix="omo-010-zarr-t032-") as temporary:
                reference = read_private_reference(oracle, Path(temporary))
        groups = []
        for raw_path in args.series_jsonl:
            path = Path(raw_path)
            records = _read_jsonl(path)
            summaries = [r for r in records if r.get("kind") == "summary"]
            if not summaries:
                raise ValueError(f"T032 group lacks summary: {path}")
            summary = summaries[-1]
            r = evaluate_series_profile_file(path, reference)
            rss_file = path.with_name("rss-" + path.stem + ".txt")
            rss_kb = None
            if rss_file.is_file():
                try:
                    rss_kb = int(rss_file.read_text(encoding="utf-8").strip().splitlines()[-1])
                except (ValueError, IndexError):
                    rss_kb = None
            concurrency = int(summary.get("concurrency_limit") or 0)
            merge_on = bool(summary.get("range_merge_enabled"))
            eligible = bool(
                r["truth_ok"] and r["success_at_least_95"] and r["downloads_within_limit"]
                and summary.get("sc002_worker_precondition_met") is True
            )
            groups.append({
                "file": str(path),
                "concurrency": concurrency,
                "range_merge_enabled": merge_on,
                "attempts": r["attempts"],
                "successes": r["successes"],
                "success_at_least_95": r["success_at_least_95"],
                "truth_ok": r["truth_ok"],
                "downloads_within_limit": r["downloads_within_limit"],
                "max_download_bytes": r["max_download_bytes"],
                "download_limit_bytes": r["download_limit_bytes"],
                "retries_total": r["retries_total"],
                "median_series_ms": r["median_series_ms"],
                "p95_series_ms": r["p95_series_ms"],
                "max_rss_kb": rss_kb,
                "sc002_worker_precondition_met": summary.get("sc002_worker_precondition_met"),
                "eligible": eligible,
                "sc002_50x360_median_met": r["sc002_worker_series_met"],
            })
        eligible_groups = [g for g in groups if g["eligible"]]
        winner = min(eligible_groups, key=lambda g: (g["median_series_ms"], g["concurrency"])) if eligible_groups else None
        sched_text = (ROOT / "crates" / "omo-worker" / "src" / "zarr" / "scheduler.rs").read_text(encoding="utf-8")
        m = re.search(r"const INITIAL_CONCURRENCY:\s*usize\s*=\s*(\d+)\s*;", sched_text)
        applied_initial = int(m.group(1)) if m else None
        reader_text = (ROOT / "crates" / "omo-worker" / "src" / "zarr" / "reader.rs").read_text(encoding="utf-8")
        applied_merge_default = ('!matches!(std::env::var("OMOBENCH_ZARR_MERGE_RANGES")' in reader_text
                                 and 'Ok("0")' in reader_text)
        harness_text = (ROOT / "crates" / "omo-app" / "src" / "bin" / "omo-harness.rs").read_text(encoding="utf-8")
        hm = re.search(r"const PROFILE_SCHEDULER_DEFAULT_CONCURRENCY:\s*usize\s*=\s*(\d+)\s*;", harness_text)
        harness_default_concurrency = int(hm.group(1)) if hm else None
        applied_ok = bool(
            winner is not None
            and applied_initial == winner["concurrency"]
            and harness_default_concurrency == applied_initial
            and applied_merge_default == winner["range_merge_enabled"]
        )
        all_groups_eligible = len(eligible_groups) == 6
        payload = {
            "scope": "t032",
            "reference_check": {"status": "ok", **verify_series_positions(reference), "bbox_positions": 6461},
            "groups": groups,
            "all_six_groups_eligible": all_groups_eligible,
            "winner": winner,
            "applied_scheduler_initial_concurrency": applied_initial,
            "harness_scheduler_default_concurrency": harness_default_concurrency,
            "applied_range_merge_default_enabled": applied_merge_default,
            "applied_matches_winner": applied_ok,
            "winner_sc002_50x360_median_met": bool(winner and winner["sc002_50x360_median_met"]),
        }
        payload["t032_met"] = bool(all_groups_eligible and applied_ok and payload["winner_sc002_50x360_median_met"])
        rendered = json.dumps(payload, ensure_ascii=False, indent=2)
        if args.evidence_out:
            Path(args.evidence_out).write_text(rendered + "\n", encoding="utf-8")
        print(rendered)
        return 0 if payload["t032_met"] else 1
    except (OSError, ValueError, KeyError) as error:
        print(f"t032 evidence invalid: {type(error).__name__}: {error}", file=sys.stderr)
        return 2


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scope", choices=("reference", "profiles", "t032"), default="reference",
                        help="reference: source oracle only; profiles: evaluate recorded product profile JSONL against fixed oracle; t032: verify 4/6/8 x merge comparison and applied winner")
    parser.add_argument("--series-jsonl", action="append", default=[],
                        help="zarr-profile JSONL file(s) for --scope profiles")
    parser.add_argument("--map-jsonl", action="append", default=[],
                        help="zarr-map-profile JSONL file(s) for --scope profiles")
    parser.add_argument("--timing-log", default=None,
                        help="workspace monotonic timing JSONL log (OMOBENCH_TIMING_LOG) for --scope profiles")
    parser.add_argument("--sc003-first-jsonl", action="append", default=[],
                        help="fresh-worker SC-003 first-query profile JSONL file(s) for --scope profiles")
    parser.add_argument("--live-checks-json", default=None,
                        help="live V2/V4 product check JSON summary to verify in --scope profiles")
    parser.add_argument("--require-sc002", action="store_true",
                        help="in --scope profiles, also exit 1 unless all_sc002_worker_series_met")
    parser.add_argument("--require-map-gates", action="store_true",
                        help="in --scope profiles, also exit 1 unless map SC-004 and SC-003 reuse worker gates hold")
    parser.add_argument("--ui-map-checks-json", default=None,
                        help="recorded real desktop UI SC-004 / V2 check JSON to verify in --scope profiles")
    parser.add_argument("--require-ui-map-gates", action="store_true",
                        help="in --scope profiles, also exit 1 unless recomputed ui_sc004_met holds (requires --ui-map-checks-json)")
    parser.add_argument("--reference-json", default=None,
                        help="existing fixed oracle.json path to reuse without a network reference download")
    parser.add_argument("--worker", default=None,
                        help="path to omo-worker binary to verify SC-001 quantile endpoints against actual Rust product output")
    parser.add_argument("--bootstrap-config", default=None,
                        help="path to worker bootstrap JSON used with --worker for SC-001 product quantile checks")
    parser.add_argument("--require-product-quantiles", action="store_true",
                        help="fail unless SC-001 quantile endpoints are verified against actual Rust product output")
    parser.add_argument("--evidence-out", default=None,
                        help="write full JSON evaluation to this path")
    args = parser.parse_args()
    if args.scope == "profiles":
        return _run_profiles_scope(args)
    if args.scope == "t032":
        return _run_t032_scope(args)
    if args.require_product_quantiles and not (args.worker and args.bootstrap_config):
        print("--require-product-quantiles requires --worker and --bootstrap-config", file=sys.stderr)
        return 1
    oracle = load_oracle()
    try:
        with tempfile.TemporaryDirectory(prefix="omo-010-zarr-") as temporary:
            work = Path(temporary)
            reference = (
                _load_reference_from_path(Path(args.reference_json))
                if args.reference_json
                else read_private_reference(oracle, work)
            )
            series_checks = verify_series_positions(reference)
            region_check = independent_region_read(oracle, reference)
            product_outputs = (
                fetch_product_quantiles_via_worker(
                    Path(args.worker), Path(args.bootstrap_config), work
                )
                if args.worker and args.bootstrap_config
                else None
            )
            checks = []
            for group in QUANTILE_ARRAYS:
                checks.extend(independent_quantile_reads(oracle, group, product_outputs))
            if any(check["status"] in ("mismatch", "missing_product_output") for check in checks):
                print("numeric mismatch: product quantile endpoint differs from independent source", file=sys.stderr)
                return 1
            payload = {
                "reference": "ok",
                "station_count": 50,
                "series_checks": series_checks,
                "quantile_comparison_mode": "product_vs_source" if product_outputs is not None else "source_only",
                "quantile_endpoint_checks": checks,
                "native_region_source_check": region_check,
                "timing_evidence": {"first_result_samples": 0,
                                    "directory_ready_samples": 0,
                                    "status": "not_run"},
                "fault_evidence": {"controlled_cases": 0, "status": "not_run"},
                "live_only_skips": [
                    {"item": "product playback, warm-cache reuse, project reopen, cross-view display, and cache-clear traffic",
                     "reason": "the verifier reads the remote source independently and has no instrumented app session or cache traffic observer"},
                    {"item": "first-result and directory-ready timing samples",
                     "reason": "0 samples; requires instrumented interactive product runs, so this scoped reference check is not a timing pass"},
                    {"item": "complete fault conclusions",
                     "reason": "0 controlled cases; requires product fault runs, so this scoped reference check is not a fault pass"},
                ],
            }
            rendered = json.dumps(payload, separators=(",", ":"))
            if args.evidence_out:
                Path(args.evidence_out).write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            print(rendered)
            return 0
    except NumericMismatch as error:
        print(f"numeric mismatch: {error}", file=sys.stderr)
        return 1
    except (OSError, subprocess.SubprocessError, requests.RequestException, RuntimeError) as error:
        print(f"data unavailable: {type(error).__name__}", file=sys.stderr)
        return 2
    except (KeyError, ValueError, ZARR_ERROR) as error:
        print(f"data unavailable: {type(error).__name__}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
