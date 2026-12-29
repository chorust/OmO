"""Read the WeatherNext validation selections with zarr-python and GCS HTTPS."""

import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import time

import numpy as np
import requests
import zarr
from zarr.abc.store import OffsetByteRequest, RangeByteRequest, Store, SuffixByteRequest

SOURCE = "gs://weathernext_3_0_0_statistics/zarr/predictions.zarr"
BASE_URL = SOURCE.replace("gs://", "https://storage.googleapis.com/", 1)
RESOLUTION = "res_0p1"
INIT_HOUR = 26064
ANCHOR_LAT = 34.3
ANCHOR_LON = 108.9
TEMPERATURE = "temperature_2m_mean"
WIND = "wind_speed_100m_mean"
MAX_ATTEMPTS = 5
MAX_REQUESTS = 160
MAX_BYTES = 32 * 1024 * 1024


class GcsHttpStore(Store):
    supports_writes = False
    supports_deletes = False
    supports_listing = False

    def __init__(self, session, worker):
        super().__init__(read_only=True)
        self.session = session
        self.worker = worker
        self.cache = {}
        self.traffic = dict(requests=0, range_requests=0, bytes_received=0,
                            cache_hits=0, retries=0, retries_429=0)

    def _fetch(self, key, byte_range):
        cache_key = (key, byte_range)
        if cache_key in self.cache:
            self.traffic["cache_hits"] += 1
            return self.cache[cache_key]

        headers = {}
        if isinstance(byte_range, RangeByteRequest):
            headers["Range"] = f"bytes={byte_range.start}-{byte_range.end - 1}"
        elif isinstance(byte_range, SuffixByteRequest):
            headers["Range"] = f"bytes=-{byte_range.suffix}"
        elif isinstance(byte_range, OffsetByteRequest):
            headers["Range"] = f"bytes={byte_range.offset}-"

        for attempt in range(MAX_ATTEMPTS):
            if self.traffic["requests"] >= MAX_REQUESTS:
                raise RuntimeError("GCS request limit reached")
            self.traffic["requests"] += 1
            self.traffic["range_requests"] += bool(headers)
            try:
                with self.session.get(f"{BASE_URL}/{key}", headers=headers,
                                      timeout=(5, 20), stream=True,
                                      allow_redirects=False) as response:
                    status = response.status_code
                    if status == 404:
                        self.cache[cache_key] = None
                        return None
                    if status == (206 if headers else 200):
                        remaining = MAX_BYTES - self.traffic["bytes_received"]
                        declared = response.headers.get("Content-Length")
                        if declared is not None and int(declared) > remaining:
                            raise RuntimeError("GCS response would exceed the byte limit")
                        data = response.content
                        self.traffic["bytes_received"] += len(data)
                        if len(data) > remaining:
                            raise RuntimeError("GCS byte limit exceeded")
                        self.cache[cache_key] = data
                        return data
                    if status not in (429, 500, 502, 503, 504) or attempt + 1 == MAX_ATTEMPTS:
                        raise RuntimeError(f"GCS returned HTTP {status} for {key}")
                    retry_after = response.headers.get("Retry-After", "")
            except requests.RequestException as exc:
                raise RuntimeError(f"GCS request failed for {key} ({type(exc).__name__})") from None
            self.traffic["retries"] += 1
            self.traffic["retries_429"] += status == 429
            delay = 0.5 * (2 ** attempt)
            if retry_after.isdigit():
                delay = max(delay, min(8, int(retry_after)))
            time.sleep(delay)

    async def get(self, key, prototype, byte_range=None):
        loop = asyncio.get_running_loop()
        data = await loop.run_in_executor(self.worker, self._fetch, key, byte_range)
        return None if data is None else prototype.buffer.from_bytes(data)

    async def get_partial_values(self, prototype, key_ranges):
        return await asyncio.gather(*(self.get(key, prototype, byte_range)
                                      for key, byte_range in key_ranges))

    async def exists(self, key):
        loop = asyncio.get_running_loop()
        return await loop.run_in_executor(self.worker, self._fetch, key, RangeByteRequest(0, 1)) is not None

    async def set(self, key, value):
        raise NotImplementedError

    async def delete(self, key):
        raise NotImplementedError

    def list(self):
        raise NotImplementedError

    def list_prefix(self, prefix):
        raise NotImplementedError

    def list_dir(self, prefix):
        raise NotImplementedError

    def __eq__(self, other):
        return self is other


def read_selections(store):
    group = zarr.open_consolidated(store=store, mode="r")[RESOLUTION]
    lat = group["lat"][:]
    lon = group["lon"][:]
    init_matches = np.flatnonzero(group["init_time"][:] == INIT_HOUR)
    if init_matches.size != 1:
        raise RuntimeError(f"Expected exactly one initialization at hour {INIT_HOUR}")
    init_index = int(init_matches[0])
    if not np.array_equal(group["lead_time"][:], np.arange(1, 361)):
        raise RuntimeError("Unexpected lead time coordinates")

    temperature = group[TEMPERATURE]
    wind = group[WIND]
    dimensions = ("init_time", "lead_time", "lat", "lon")
    if temperature.metadata.dimension_names != dimensions or wind.metadata.dimension_names != dimensions:
        raise RuntimeError("Unexpected temperature or wind dimension order")

    rng = np.random.default_rng(42)
    station_lat = rng.uniform(31.5, 39.5, 50)
    station_lon = rng.uniform(105.5, 111.5, 50)
    sample_lat = np.append(station_lat, ANCHOR_LAT)
    sample_lon = np.append(station_lon, ANCHOR_LON)
    lat_idx = np.abs(sample_lat[:, None] - lat).argmin(axis=1)
    lon_idx = np.abs(sample_lon[:, None] - lon).argmin(axis=1)
    anchor_lat_idx, anchor_lon_idx = int(lat_idx[-1]), int(lon_idx[-1])

    lat_start, lon_start = int(lat_idx.min()), int(lon_idx.min())
    sample_block = temperature[init_index, :360,
                               lat_start:int(lat_idx.max()) + 1,
                               lon_start:int(lon_idx.max()) + 1]
    samples = sample_block[:, lat_idx - lat_start, lon_idx - lon_start]

    box_lat, = np.where((lat >= 31) & (lat <= 40))
    box_lon, = np.where((lon >= 105) & (lon <= 112))
    box_lat = box_lat[np.argsort(lat[box_lat])]
    box_lon = box_lon[np.argsort(lon[box_lon])]
    box = temperature.oindex[init_index, 23, box_lat, box_lon]
    wind_values = wind[init_index, :48, anchor_lat_idx, anchor_lon_idx]
    selections = {"point": samples[:, -1], "bbox": box,
                  "stations": samples[:, :-1].T, "wind": wind_values}
    max_lead = float(group["max_lead_hours"][init_index])
    return {
        **{name: json_values(values) for name, values in selections.items()},
        "indices": np.column_stack((lat_idx[:-1], lon_idx[:-1])).tolist(),
        "positions": np.column_stack((station_lat, station_lon)).tolist(),
        "shapes": {name: list(values.shape) for name, values in selections.items()},
        "source": SOURCE,
        "resolution": RESOLUTION,
        "zarr_version": zarr.__version__,
        "init_time": "2026-12-22T00:00:00Z",
        "init_time_hours_since_2024_01_01": INIT_HOUR,
        "init_index": init_index,
        "anchor_indices": [anchor_lat_idx, anchor_lon_idx],
        "anchor_grid_position": [float(lat[anchor_lat_idx]), float(lon[anchor_lon_idx])],
        "units": {TEMPERATURE: temperature.attrs["units"], WIND: wind.attrs["units"]},
        "is_processed": int(group["is_processed"][init_index]),
        "max_lead_hours": None if np.isnan(max_lead) else max_lead,
        "traffic": store.traffic,
    }


def json_values(values):
    flat = values.ravel(order="C")
    result = flat.astype(object)
    result[np.isnan(flat)] = None
    return result.tolist()


def main(output):
    try:
        token = subprocess.check_output(
            ["gcloud", "--no-log-http", "auth", "print-access-token"],
            env={**os.environ, "CLOUDSDK_CORE_DISABLE_FILE_LOGGING": "true"},
            stderr=subprocess.DEVNULL, text=True, timeout=30,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        raise SystemExit("gcloud could not provide an access token") from None
    if not token:
        raise SystemExit("gcloud returned an empty access token")

    # A single worker reuses the HTTPS connection and bounds concurrent requests.
    with requests.Session() as session, ThreadPoolExecutor(max_workers=1) as worker:
        session.headers.update(Authorization=f"Bearer {token}", **{"Accept-Encoding": "identity"})
        del token
        result = read_selections(GcsHttpStore(session, worker))
    output.write_text(json.dumps(result, allow_nan=False, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    main(parser.parse_args().output)
