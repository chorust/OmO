#!/usr/bin/env python3
"""Static parity guard for the first-party WGSL decoder/compute ABI.

A live GPU run remains part of T025/V7. This verifier catches drift in the shader entry points,
NaN policy, nearest texel access, and post-decode interpolation contract before that gate runs.
"""
from __future__ import annotations

import argparse
import pathlib

REQUIRED_DECODER_ENTRIES = {
    "decode_identity",
    "decode_linear_rgb",
    "decode_palette",
    "reject_isolated_palette_pixels",
}
REQUIRED_COMPUTE_ENTRIES = {"execute_binary_mask_colorize"}
REQUIRED_TOKENS = {
    "textureLoad(input_tex",
    "REJECT_ISOLATED",
    "bilinear_scalar",
    "valid_scalar",
    "is_finite_f32",
    "vec3<f32>(2.4)",
    "qnan()",
}
REQUIRED_SAMPLING_TOKENS = {
    "o1280_nx",
    "o1280_row_offset",
    "o1280_lat",
    "bracket_o1280_rows",
}
FORBIDDEN_WGSL_TOKENS = {"isFinite(", "const QNAN"}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    web = args.root / "web/omo-map-web/src/wgsl"
    decoders = (web / "decoders.wgsl").read_text()
    sampling = (web / "sampling.wgsl").read_text()
    graph = (web / "compute_graph.wgsl").read_text()
    missing = [entry for entry in REQUIRED_DECODER_ENTRIES if f"fn {entry}" not in decoders]
    missing += [entry for entry in REQUIRED_COMPUTE_ENTRIES if f"fn {entry}" not in graph]
    missing += [token for token in REQUIRED_TOKENS if token not in decoders]
    missing += [token for token in REQUIRED_SAMPLING_TOKENS if token not in sampling]
    if "is_finite_f32" not in graph:
        missing.append("compute_graph.wgsl:is_finite_f32")
    forbidden = [
        f"{name}:{token}"
        for name, text in (
            ("decoders.wgsl", decoders),
            ("sampling.wgsl", sampling),
            ("compute_graph.wgsl", graph),
        )
        for token in FORBIDDEN_WGSL_TOKENS
        if token in text
    ]
    if missing or forbidden:
        problems = []
        if missing:
            problems.append("missing: " + ", ".join(sorted(missing)))
        if forbidden:
            problems.append("forbidden: " + ", ".join(sorted(forbidden)))
        raise SystemExit("WGSL parity contract failed (" + "; ".join(problems) + ")")
    print("wgsl parity contract: shader ABI, sRGB gamma, O1280 geometry, and NaN/interpolation guards present")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
