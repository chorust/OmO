use omo_engine::block_arena::{BlockArenaReader, BlockArenaWriter};
use omo_protocol::{
    data_source::{BlockPixelFormat, GridGeometry, NumericBlockRef, ScalarDtype, ValueDecoderSpec},
    map::{TileCoord, ValueProvenance},
};

#[test]
fn generation_arena_round_trips_raw_scalar_tile_without_loose_rgba_files() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = BlockArenaWriter::new(temp.path(), 3).unwrap();
    let values = [1.25f32, f32::NAN, -3.5];
    let bytes = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect::<Vec<_>>();
    let (transport, content_sha256) = writer.append("forecast-1", &bytes).unwrap();
    let block = NumericBlockRef {
        block_id: "forecast-1".into(),
        source_id: "forecast".into(),
        generation: 3,
        provenance: ValueProvenance::NativeNumeric,
        geometry: GridGeometry::WebMercatorTile {
            coord: TileCoord { z: 2, x: 1, y: 1 },
            width: 3,
            height: 1,
        },
        pixel_format: BlockPixelFormat::R32Float,
        decoder: ValueDecoderSpec::IdentityFloat {
            dtype: ScalarDtype::F32,
            scale: 1.0,
            offset: 0.0,
            no_data: None,
        },
        transport,
        content_sha256,
        source_object: None,
        snapshot_id: None,
    };
    let reader = BlockArenaReader::open(&block).unwrap();
    assert_eq!(reader.bytes(), bytes);
    assert_eq!(
        reader.arena_path().file_name().unwrap().to_string_lossy(),
        "blocks.arena"
    );
    let generation_dir = temp.path().join("results/g3");
    let files = std::fs::read_dir(generation_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(files, ["blocks.arena"]);
}
