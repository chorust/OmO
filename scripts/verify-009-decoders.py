#!/usr/bin/env python3
"""Independent scalar oracle for Spec 009 CPU/WGSL decoder vectors."""

from __future__ import annotations

import argparse
import json
import math
import struct
import sys
from typing import Iterable


def f32(value: float) -> float:
    return struct.unpack("<f", struct.pack("<f", value))[0]


def linear_rgb(pixel: Iterable[int], weights: list[float], offset: float,
               no_data_rgb: list[int] | None = None) -> float:
    r, g, b, a = pixel
    if a == 0 or (no_data_rgb is not None and [r, g, b] == no_data_rgb):
        return math.nan
    return f32(f32(offset) + f32(f32(r) * f32(weights[0]))
               + f32(f32(g) * f32(weights[1])) + f32(f32(b) * f32(weights[2])))


def linear_rgb_bytes(pixels: list[list[int]], weights: list[float], offset: float,
                     no_data_rgb: list[int] | None = None) -> list[float | None]:
    return [number_or_none(linear_rgb(pixel, weights, offset, no_data_rgb))
            for pixel in pixels]


def _lab(rgb: list[int]) -> tuple[float, float, float]:
    channels = []
    for value in rgb:
        channel = value / 255.0
        channels.append(channel / 12.92 if channel <= 0.04045
                        else ((channel + 0.055) / 1.055) ** 2.4)
    x = (channels[0] * 0.4124564 + channels[1] * 0.3575761
         + channels[2] * 0.1804375) / 0.95047
    y = channels[0] * 0.2126729 + channels[1] * 0.7151522 + channels[2] * 0.0721750
    z = (channels[0] * 0.0193339 + channels[1] * 0.1191920
         + channels[2] * 0.9503041) / 1.08883

    def transform(value: float) -> float:
        return value ** (1.0 / 3.0) if value > 0.008856451679 else 7.787037037 * value + 16.0 / 116.0

    fx, fy, fz = transform(x), transform(y), transform(z)
    return 116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)


def _space(rgb: list[int], metric: str) -> tuple[float, float, float]:
    return tuple(float(v) for v in rgb) if metric == "rgb_euclidean" else _lab(rgb)


def sample_nearest(texels: list[list[int]], u: float) -> list[int]:
    """Nearest normalized texture lookup with clamp-to-edge addressing."""
    index = min(len(texels) - 1, max(0, math.floor(u * len(texels))))
    return texels[index]


def palette_lut(pixel: list[int], stops: list[dict], metric: str,
                max_dist: float) -> float:
    r, g, b, alpha = pixel
    if alpha == 0:
        return math.nan
    color = _space([r, g, b], metric)
    stop_colors = [_space(stop["rgb"], metric) for stop in stops]
    best_dist = math.inf
    best_value = math.nan
    for index in range(len(stops) - 1):
        c0, c1 = stop_colors[index], stop_colors[index + 1]
        delta = tuple(c1[i] - c0[i] for i in range(3))
        length2 = sum(component * component for component in delta)
        relative = tuple(color[i] - c0[i] for i in range(3))
        t = min(1.0, max(0.0, sum(relative[i] * delta[i] for i in range(3)) / length2))
        nearest = tuple(c0[i] + delta[i] * t for i in range(3))
        dist2 = sum((color[i] - nearest[i]) ** 2 for i in range(3))
        if dist2 < best_dist:
            best_dist = dist2
            left, right = stops[index]["value"], stops[index + 1]["value"]
            best_value = f32(f32(left) + f32(f32(right - left) * f32(t)))
    return math.nan if math.sqrt(best_dist) > max_dist else best_value


def number_or_none(value: float) -> float | None:
    return value if math.isfinite(value) else None


def run_vectors() -> None:
    # IdentityFloat arithmetic uses f32 operands and produces f32 output.
    identity = [f32(f32(value) * f32(2.0) + f32(-1.0)) for value in (0.0, 1.5, -2.0)]
    assert identity == [-1.0, 2.0, -5.0]

    terrain = linear_rgb_bytes(
        [[1, 2, 3, 255], [10, 20, 30, 255], [4, 5, 6, 0]],
        [0.1, 0.01, 0.001], 0.25, [10, 20, 30],
    )
    assert terrain[:2] == [f32(0.25 + 0.1 + 0.02 + 0.003), None]
    assert terrain[2] is None

    # A sharp red/blue boundary must be sampled with Nearest before inversion.
    # Linear RGB filtering would manufacture purple at the seam, which the
    # piecewise palette correctly maps to 50; nearest texel lookup yields only
    # the two source category values (10 and 90).
    stops = [
        {"rgb": [255, 0, 0], "value": 10.0},
        {"rgb": [0, 0, 255], "value": 90.0},
    ]
    source_texels = [[255, 0, 0, 255], [0, 0, 255, 255]]
    edge_samples = [sample_nearest(source_texels, 0.499), sample_nearest(source_texels, 0.501)]
    decoded = [palette_lut(pixel, stops, "rgb_euclidean", 8.0) for pixel in edge_samples]
    assert decoded == [10.0, 90.0]
    assert 50.0 not in decoded
    assert palette_lut([128, 0, 128, 255], stops, "rgb_euclidean", 8.0) == 50.0

    # CIE Lab distance follows the same rejection/mask contract for off-palette
    # labels, and alpha-zero values preserve the NaN mask.
    assert math.isnan(palette_lut([0, 255, 0, 255], stops, "cie_lab", 1.0))
    assert math.isnan(palette_lut([255, 0, 0, 0], stops, "rgb_euclidean", 8.0))
    print("Spec 009 decoder oracle: IdentityFloat, LinearRgb and PaletteLut vectors passed")
    return {
        "identity": identity,
        "linear_rgb": terrain,
        "palette_lut": decoded,
    }


def compare_outputs(reference: dict, candidate: dict) -> None:
    tolerances = {"identity": 0.0, "linear_rgb": 1e-4, "palette_lut": 1e-4}
    for key, tolerance in tolerances.items():
        expected, actual = reference[key], candidate.get(key)
        assert isinstance(actual, list) and len(actual) == len(expected), f"{key}: shape mismatch"
        for index, (left, right) in enumerate(zip(expected, actual)):
            if left is None or right is None:
                assert left is right, f"{key}[{index}]: NaN mask mismatch ({left!r} vs {right!r})"
            else:
                assert abs(float(left) - float(right)) <= tolerance, (
                    f"{key}[{index}]: {left!r} != {right!r} (tolerance {tolerance})"
                )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="run built-in decoder vectors")
    parser.add_argument("--compare", metavar="JSON", help="compare candidate decoder outputs to these vectors")
    args = parser.parse_args()
    try:
        reference = run_vectors()
        if args.compare:
            with open(args.compare, encoding="utf-8") as stream:
                compare_outputs(reference, json.load(stream))
            print("candidate decoder outputs match the independent oracle")
    except (AssertionError, OSError, json.JSONDecodeError, KeyError) as error:
        print(f"decoder oracle failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
