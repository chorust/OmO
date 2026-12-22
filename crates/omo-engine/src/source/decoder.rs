//! CPU reference decoder for numeric and RGBA8 source pixels.

use omo_protocol::data_source::{ColorMetric, DecodeStats, ScalarDtype, ValueDecoderSpec};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq)]
pub enum DecoderInput {
    Float32(Vec<f32>),
    /// Raw IEEE-754 binary16 bit patterns.
    Float16(Vec<u16>),
    /// Straight RGBA8 pixels.
    Rgba8(Vec<[u8; 4]>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodeOutput {
    pub values: Vec<f32>,
    pub stats: DecodeStats,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PixelDecodeStatus {
    Valid,
    AlphaZero,
    NoData,
    RejectedDist,
    RejectedIsolated,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum DecodeError {
    #[error("decoder specification is invalid: {0}")]
    InvalidSpec(String),
    #[error("input format does not match decoder specification")]
    InputFormatMismatch,
    #[error("expected {expected} pixels, got {actual}")]
    PixelCountMismatch { expected: usize, actual: usize },
    #[error("image dimensions overflow")]
    DimensionsOverflow,
}

pub fn decode(
    spec: &ValueDecoderSpec,
    input: DecoderInput,
    width: usize,
    height: usize,
) -> Result<DecodeOutput, DecodeError> {
    decode_classified(spec, input, width, height).map(|(output, _)| output)
}

pub fn decode_classified(
    spec: &ValueDecoderSpec,
    input: DecoderInput,
    width: usize,
    height: usize,
) -> Result<(DecodeOutput, Vec<PixelDecodeStatus>), DecodeError> {
    spec.validate().map_err(DecodeError::InvalidSpec)?;
    let total = width
        .checked_mul(height)
        .ok_or(DecodeError::DimensionsOverflow)?;
    let mismatch = |actual| DecodeError::PixelCountMismatch {
        expected: total,
        actual,
    };
    let mut stats = DecodeStats {
        total_px: total as u64,
        ..DecodeStats::default()
    };
    let mut statuses = Vec::with_capacity(total);
    let values = match (spec, input) {
        (
            ValueDecoderSpec::IdentityFloat {
                dtype: ScalarDtype::F32,
                scale,
                offset,
                no_data,
            },
            DecoderInput::Float32(raw),
        ) => {
            if raw.len() != total {
                return Err(mismatch(raw.len()));
            }
            raw.into_iter()
                .map(|v| {
                    let decoded = if !v.is_finite() || no_data.is_some_and(|n| v == n) {
                        statuses.push(PixelDecodeStatus::NoData);
                        f32::NAN
                    } else {
                        let value = v * scale + offset;
                        if value.is_finite() {
                            stats.valid_px += 1;
                            statuses.push(PixelDecodeStatus::Valid);
                        } else {
                            statuses.push(PixelDecodeStatus::NoData);
                        }
                        value
                    };
                    decoded
                })
                .collect()
        }
        (
            ValueDecoderSpec::IdentityFloat {
                dtype: ScalarDtype::F16,
                scale,
                offset,
                no_data,
            },
            DecoderInput::Float16(raw),
        ) => {
            if raw.len() != total {
                return Err(mismatch(raw.len()));
            }
            raw.into_iter()
                .map(|bits| {
                    let v = f16_to_f32(bits);
                    let decoded = if !v.is_finite() || no_data.is_some_and(|n| v == n) {
                        statuses.push(PixelDecodeStatus::NoData);
                        f32::NAN
                    } else {
                        let value = v * scale + offset;
                        if value.is_finite() {
                            stats.valid_px += 1;
                            statuses.push(PixelDecodeStatus::Valid);
                        } else {
                            statuses.push(PixelDecodeStatus::NoData);
                        }
                        value
                    };
                    decoded
                })
                .collect()
        }
        (
            ValueDecoderSpec::LinearRgb {
                weights,
                offset,
                no_data_rgb,
            },
            DecoderInput::Rgba8(pixels),
        ) => {
            if pixels.len() != total {
                return Err(mismatch(pixels.len()));
            }
            pixels
                .into_iter()
                .map(|[r, g, b, a]| {
                    if a == 0 {
                        stats.alpha_zero_px += 1;
                        statuses.push(PixelDecodeStatus::AlphaZero);
                        return f32::NAN;
                    }
                    if no_data_rgb.is_some_and(|nd| nd == [r, g, b]) {
                        statuses.push(PixelDecodeStatus::NoData);
                        return f32::NAN;
                    }
                    stats.valid_px += 1;
                    statuses.push(PixelDecodeStatus::Valid);
                    *offset
                        + f32::from(r) * weights[0]
                        + f32::from(g) * weights[1]
                        + f32::from(b) * weights[2]
                })
                .collect()
        }
        (
            ValueDecoderSpec::PaletteLut {
                stops,
                metric,
                max_dist,
                reject_isolated_px,
            },
            DecoderInput::Rgba8(pixels),
        ) => {
            if pixels.len() != total {
                return Err(mismatch(pixels.len()));
            }
            let (mut values, rejected) = palette(
                stops,
                *metric,
                *max_dist,
                &pixels,
                &mut stats,
                &mut statuses,
            );
            stats.rejected_dist_px = rejected;
            if *reject_isolated_px {
                let before = values.clone();
                for idx in 0..total {
                    if !before[idx].is_finite() {
                        continue;
                    }
                    let x = idx % width.max(1);
                    let y = idx / width.max(1);
                    let mut neighbors = 0;
                    for dy in -1isize..=1 {
                        for dx in -1isize..=1 {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let nx = x as isize + dx;
                            let ny = y as isize + dy;
                            if nx >= 0 && ny >= 0 && nx < width as isize && ny < height as isize {
                                if before[ny as usize * width + nx as usize].is_finite() {
                                    neighbors += 1;
                                }
                            }
                        }
                    }
                    if neighbors < 2 {
                        values[idx] = f32::NAN;
                        statuses[idx] = PixelDecodeStatus::RejectedIsolated;
                        stats.rejected_isolated_px += 1;
                    }
                }
            }
            stats.valid_px = values.iter().filter(|v| v.is_finite()).count() as u64;
            values
        }
        (ValueDecoderSpec::DisplayOnly, _) => {
            return Err(DecodeError::InvalidSpec(
                "display_only source cannot be decoded as numeric data".into(),
            ));
        }
        _ => return Err(DecodeError::InputFormatMismatch),
    };
    Ok((DecodeOutput { values, stats }, statuses))
}

fn palette(
    stops: &[omo_protocol::data_source::PaletteStop],
    metric: ColorMetric,
    max_dist: f32,
    pixels: &[[u8; 4]],
    stats: &mut DecodeStats,
    statuses: &mut Vec<PixelDecodeStatus>,
) -> (Vec<f32>, u64) {
    let stop_colors: Vec<[f64; 3]> = stops.iter().map(|s| color_space(s.rgb, metric)).collect();
    let mut rejected = 0;
    let values = pixels
        .iter()
        .map(|&[r, g, b, a]| {
            if a == 0 {
                stats.alpha_zero_px += 1;
                statuses.push(PixelDecodeStatus::AlphaZero);
                return f32::NAN;
            }
            let color = color_space([r, g, b], metric);
            let mut best_dist = f64::INFINITY;
            let mut best_value = f32::NAN;
            for i in 0..stops.len() - 1 {
                let c0 = stop_colors[i];
                let c1 = stop_colors[i + 1];
                let delta = sub(c1, c0);
                let length2 = dot(delta, delta);
                let t = (dot(sub(color, c0), delta) / length2).clamp(0.0, 1.0);
                let nearest = add(c0, scale(delta, t));
                let dist2 = dot(sub(color, nearest), sub(color, nearest));
                if dist2 < best_dist {
                    best_dist = dist2;
                    best_value = stops[i].value + (stops[i + 1].value - stops[i].value) * t as f32;
                }
            }
            if best_dist.sqrt() > f64::from(max_dist) {
                rejected += 1;
                statuses.push(PixelDecodeStatus::RejectedDist);
                f32::NAN
            } else {
                statuses.push(PixelDecodeStatus::Valid);
                best_value
            }
        })
        .collect();
    (values, rejected)
}

fn color_space(rgb: [u8; 3], metric: ColorMetric) -> [f64; 3] {
    let c = rgb.map(|v| {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    if metric == ColorMetric::RgbEuclidean {
        return rgb.map(f64::from);
    }
    let x = (c[0] * 0.4124564 + c[1] * 0.3575761 + c[2] * 0.1804375) / 0.95047;
    let y = c[0] * 0.2126729 + c[1] * 0.7151522 + c[2] * 0.0721750;
    let z = (c[0] * 0.0193339 + c[1] * 0.1191920 + c[2] * 0.9503041) / 1.08883;
    let f = |v: f64| {
        if v > 0.008856451679 {
            v.cbrt()
        } else {
            7.787037037 * v + 16.0 / 116.0
        }
    };
    let (fx, fy, fz) = (f(x), f(y), f(z));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}
fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn scale(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Convert IEEE-754 binary16 bits to f32, including subnormals and signed zero.
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1f);
    let frac = u32::from(bits & 0x03ff);
    match exp {
        0 if frac == 0 => f32::from_bits(sign),
        0 => {
            let shift = frac.leading_zeros() - 21;
            let exponent = 113 - shift;
            f32::from_bits(sign | (exponent << 23) | ((frac << (shift + 13)) & 0x7f_ffff))
        }
        31 => f32::from_bits(sign | 0x7f80_0000 | (frac << 13)),
        _ => f32::from_bits(sign | ((exp + 112) << 23) | (frac << 13)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_protocol::data_source::{PaletteStop, ScalarDtype};

    #[test]
    fn identity_f32_and_f16() {
        let spec = ValueDecoderSpec::IdentityFloat {
            dtype: ScalarDtype::F32,
            scale: 2.0,
            offset: 1.0,
            no_data: Some(-1.0),
        };
        let out = decode(
            &spec,
            DecoderInput::Float32(vec![2.0, -1.0, f32::INFINITY]),
            3,
            1,
        )
        .unwrap();
        assert_eq!(out.values[0], 5.0);
        assert!(out.values[1].is_nan() && out.values[2].is_nan());
        let half = ValueDecoderSpec::IdentityFloat {
            dtype: ScalarDtype::F16,
            scale: 1.0,
            offset: 0.0,
            no_data: None,
        };
        assert_eq!(
            decode(&half, DecoderInput::Float16(vec![0x3c00]), 1, 1)
                .unwrap()
                .values,
            vec![1.0]
        );
        assert_eq!(f16_to_f32(0x0001), 2.0_f32.powi(-24));
    }

    #[test]
    fn linear_rgb_formula_and_alpha() {
        let spec = ValueDecoderSpec::LinearRgb {
            weights: [1.0, 2.0, 3.0],
            offset: 4.0,
            no_data_rgb: None,
        };
        let out = decode(
            &spec,
            DecoderInput::Rgba8(vec![[1, 2, 3, 255], [5, 6, 7, 0]]),
            2,
            1,
        )
        .unwrap();
        assert_eq!(out.values[0], 18.0);
        assert!(out.values[1].is_nan());
        assert_eq!(out.stats.alpha_zero_px, 1);
    }

    #[test]
    fn palette_projects_only_to_sharp_segments_and_counts_rejections() {
        let spec = ValueDecoderSpec::PaletteLut {
            stops: vec![
                PaletteStop {
                    rgb: [0, 0, 0],
                    value: 0.0,
                },
                PaletteStop {
                    rgb: [255, 0, 0],
                    value: 1.0,
                },
                PaletteStop {
                    rgb: [255, 255, 255],
                    value: 2.0,
                },
            ],
            metric: ColorMetric::RgbEuclidean,
            max_dist: 2.0,
            reject_isolated_px: false,
        };
        let out = decode(
            &spec,
            DecoderInput::Rgba8(vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 0, 0]]),
            3,
            1,
        )
        .unwrap();
        assert_eq!(out.values[0], 1.0);
        assert!(out.values[1].is_nan() && out.values[2].is_nan());
        assert_eq!(out.stats.rejected_dist_px, 1);
        assert_eq!(out.stats.alpha_zero_px, 1);
        assert_eq!(out.stats.valid_px, 1);
    }

    #[test]
    fn palette_masks_isolated_pixels() {
        let spec = ValueDecoderSpec::PaletteLut {
            stops: vec![
                PaletteStop {
                    rgb: [0, 0, 0],
                    value: 0.0,
                },
                PaletteStop {
                    rgb: [255, 0, 0],
                    value: 1.0,
                },
            ],
            metric: ColorMetric::RgbEuclidean,
            max_dist: 1.0,
            reject_isolated_px: true,
        };
        let out = decode(
            &spec,
            DecoderInput::Rgba8(vec![[255, 0, 0, 255], [0, 0, 0, 255], [255, 0, 0, 255]]),
            3,
            1,
        )
        .unwrap();
        assert_eq!(out.stats.rejected_isolated_px, 2);
        assert_eq!(out.stats.valid_px, 1);
        assert!(out.values[0].is_nan() && out.values[1].is_finite() && out.values[2].is_nan());
    }
}
