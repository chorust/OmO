use omo_engine::source::decoder::{DecoderInput, decode};
use omo_protocol::data_source::{ColorMetric, PaletteStop, ScalarDtype, ValueDecoderSpec};

#[test]
fn identity_float32_and_float16_decode_scale_offset_and_no_data() {
    let f32_spec = ValueDecoderSpec::IdentityFloat {
        dtype: ScalarDtype::F32,
        scale: 2.0,
        offset: 1.0,
        no_data: Some(-999.0),
    };
    let out = decode(
        &f32_spec,
        DecoderInput::Float32(vec![2.0, -999.0, f32::INFINITY]),
        3,
        1,
    )
    .unwrap();
    assert_eq!(out.values[0], 5.0);
    assert!(out.values[1].is_nan() && out.values[2].is_nan());
    assert_eq!(out.stats.valid_px, 1);

    let f16_spec = ValueDecoderSpec::IdentityFloat {
        dtype: ScalarDtype::F16,
        scale: 1.0,
        offset: 0.0,
        no_data: None,
    };
    let half = decode(&f16_spec, DecoderInput::Float16(vec![0x3c00, 0x0001]), 2, 1).unwrap();
    assert_eq!(half.values, [1.0, 2.0f32.powi(-24)]);
}

#[test]
fn spec009_oracle_vectors_match_the_cpu_decoder() {
    let identity = ValueDecoderSpec::IdentityFloat {
        dtype: ScalarDtype::F32,
        scale: 2.0,
        offset: -1.0,
        no_data: None,
    };
    let identity_values = decode(&identity, DecoderInput::Float32(vec![0.0, 1.5, -2.0]), 3, 1)
        .unwrap()
        .values;
    assert_eq!(identity_values, [-1.0, 2.0, -5.0]);

    let linear = ValueDecoderSpec::LinearRgb {
        weights: [0.1, 0.01, 0.001],
        offset: 0.25,
        no_data_rgb: Some([10, 20, 30]),
    };
    let linear_values = decode(
        &linear,
        DecoderInput::Rgba8(vec![[1, 2, 3, 255], [10, 20, 30, 255], [4, 5, 6, 0]]),
        3,
        1,
    )
    .unwrap()
    .values;
    assert!((linear_values[0] - 0.373).abs() <= 1e-6);
    assert!(linear_values[1].is_nan() && linear_values[2].is_nan());

    let palette = ValueDecoderSpec::PaletteLut {
        stops: vec![
            PaletteStop {
                rgb: [255, 0, 0],
                value: 10.0,
            },
            PaletteStop {
                rgb: [0, 0, 255],
                value: 90.0,
            },
        ],
        metric: ColorMetric::RgbEuclidean,
        max_dist: 8.0,
        reject_isolated_px: false,
    };
    let palette_values = decode(
        &palette,
        DecoderInput::Rgba8(vec![[255, 0, 0, 255], [0, 0, 255, 255]]),
        2,
        1,
    )
    .unwrap()
    .values;
    assert_eq!(palette_values, [10.0, 90.0]);

    if let Some(path) = std::env::var_os("OMO_009_ORACLE_OUTPUT") {
        let as_json = |values: &[f32]| {
            values
                .iter()
                .map(|value| value.is_finite().then_some(*value))
                .collect::<Vec<_>>()
        };
        let candidate = serde_json::json!({
            "identity": as_json(&identity_values),
            "linear_rgb": as_json(&linear_values),
            "palette_lut": as_json(&palette_values),
        });
        std::fs::write(path, serde_json::to_vec(&candidate).unwrap()).unwrap();
    }
}

#[test]
fn linear_rgb_formula_and_palette_segment_rejection_preserve_nan_mask() {
    let linear = ValueDecoderSpec::LinearRgb {
        weights: [1.0, 2.0, 3.0],
        offset: 4.0,
        no_data_rgb: None,
    };
    let out = decode(
        &linear,
        DecoderInput::Rgba8(vec![[1, 2, 3, 255], [1, 2, 3, 0]]),
        2,
        1,
    )
    .unwrap();
    assert_eq!(out.values[0], 18.0);
    assert!(out.values[1].is_nan());
    assert_eq!(out.stats.alpha_zero_px, 1);

    let palette = ValueDecoderSpec::PaletteLut {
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
        metric: ColorMetric::CieLab,
        max_dist: 1.0,
        reject_isolated_px: false,
    };
    let decoded = decode(
        &palette,
        DecoderInput::Rgba8(vec![[255, 0, 0, 255], [0, 255, 0, 255]]),
        2,
        1,
    )
    .unwrap();
    assert!((decoded.values[0] - 1.0).abs() < 1e-3);
    assert!(decoded.values[1].is_nan());
    assert_eq!(decoded.stats.rejected_dist_px, 1);
}
