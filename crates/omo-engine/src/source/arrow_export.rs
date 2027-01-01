//! Generation-scoped Arrow IPC export for decoded source values.

use std::{path::Path, sync::Arc};

use arrow::{
    array::{ArrayRef, Float32Array, Float64Array, StringArray},
    datatypes::{DataType, Field, Schema, SchemaRef},
    record_batch::RecordBatch,
};
use omo_protocol::{
    data_source::DataSourceSpec,
    result_ref::{ResultLimits, ResultRef},
    state::FailKind,
};
use thiserror::Error;

use crate::results::{ResultWriteError, write_arrow_batches};

const BATCH_ROWS: usize = 8192;

#[derive(Debug, Error)]
pub enum SourceArrowExportError {
    #[error("{0:?}")]
    Rejected(FailKind),
    #[error(transparent)]
    Write(#[from] ResultWriteError),
}

/// Write decoded `(lon, lat, value)` samples to a generation-scoped Arrow IPC result.
///
/// Rows are batched so the writer does not need to retain the entire ROI in memory. `DisplayOnly`
/// is rejected before creating any output file.
pub fn write_source_export_arrow<I>(
    spec: &DataSourceSpec,
    session_tmp: &Path,
    result_id: &str,
    generation: u64,
    rows: I,
    limits: ResultLimits,
) -> Result<ResultRef, SourceArrowExportError>
where
    I: IntoIterator<Item = (f64, f64, f32)>,
{
    spec.validate()
        .map_err(|error| SourceArrowExportError::Rejected(FailKind::InvalidArgument(error)))?;
    let provenance = spec.provenance();
    if provenance == omo_protocol::map::ValueProvenance::DisplayOnly {
        return Err(SourceArrowExportError::Rejected(FailKind::InvalidArgument(
            "DisplayOnly source cannot be exported as numeric Arrow data".into(),
        )));
    }

    let schema = arrow_schema();
    let batch_schema = schema.clone();
    let provenance_text = match provenance {
        omo_protocol::map::ValueProvenance::NativeNumeric => "native_numeric",
        omo_protocol::map::ValueProvenance::EncodedNumeric => "encoded_numeric",
        omo_protocol::map::ValueProvenance::PaletteDecoded => "palette_decoded",
        omo_protocol::map::ValueProvenance::DisplayOnly => "display_only",
    }
    .to_owned();
    let mut rows = rows.into_iter();
    let batches = std::iter::from_fn(move || {
        let chunk: Vec<_> = rows.by_ref().take(BATCH_ROWS).collect();
        if chunk.is_empty() {
            return None;
        }
        let lon = Float64Array::from_iter_values(chunk.iter().map(|row| row.0));
        let lat = Float64Array::from_iter_values(chunk.iter().map(|row| row.1));
        let value =
            Float32Array::from_iter(chunk.iter().map(|row| row.2.is_finite().then_some(row.2)));
        let provenance = StringArray::from_iter_values(std::iter::repeat_n(
            provenance_text.as_str(),
            chunk.len(),
        ));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(lon),
            Arc::new(lat),
            Arc::new(value),
            Arc::new(provenance),
        ];
        Some(RecordBatch::try_new(batch_schema.clone(), columns))
    });

    write_arrow_batches(schema, batches, session_tmp, result_id, generation, limits)
        .map_err(SourceArrowExportError::Write)
}

pub fn arrow_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("lon", DataType::Float64, false),
        Field::new("lat", DataType::Float64, false),
        Field::new("value", DataType::Float32, true),
        Field::new("provenance", DataType::Utf8, false),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::{array::Array, datatypes::Schema};
    use arrow_ipc::reader::FileReader;
    use omo_protocol::{data_source::ValueDecoderSpec, map::MapRunSelector};

    fn numeric_spec() -> DataSourceSpec {
        DataSourceSpec::OmField {
            entry_id: "fixture".into(),
            variable: "t2m".into(),
            run: MapRunSelector::LatestComplete,
            valid_time_utc: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn display_spec() -> DataSourceSpec {
        DataSourceSpec::WebTile {
            url_template: "https://tiles.example/{z}/{x}/{y}.png".into(),
            scheme: omo_protocol::data_source::TileScheme::Xyz,
            auth_profile: None,
            min_zoom: 0,
            max_zoom: 12,
            decoder: ValueDecoderSpec::DisplayOnly,
        }
    }

    #[test]
    fn writes_required_schema_rows_and_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let result = write_source_export_arrow(
            &numeric_spec(),
            dir.path(),
            "source-values",
            3,
            [(110.5, 30.25, 2.5), (111.0, 30.5, f32::NAN)],
            ResultLimits {
                rows: 100,
                bytes: 1024 * 1024,
            },
        )
        .unwrap();
        assert_eq!(result.rows, 2);
        assert!(result.path.ends_with("g3/source-values.arrow"));
        let file = std::fs::File::open(result.path).unwrap();
        let reader = FileReader::try_new(file, None).unwrap();
        let schema_binding = reader.schema();
        let schema: &Schema = schema_binding.as_ref();
        assert_eq!(
            schema
                .fields()
                .iter()
                .map(|field| (field.name().as_str(), field.data_type().clone()))
                .collect::<Vec<_>>(),
            vec![
                ("lon", DataType::Float64),
                ("lat", DataType::Float64),
                ("value", DataType::Float32),
                ("provenance", DataType::Utf8),
            ]
        );
        assert!(schema.field(2).is_nullable());
        let batch = reader.into_iter().next().unwrap().unwrap();
        let value = batch
            .column(2)
            .as_any()
            .downcast_ref::<Float32Array>()
            .unwrap();
        assert!(!value.is_null(0));
        assert_eq!(value.value(0), 2.5);
        assert!(value.is_null(1));
        let provenance = batch
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(provenance.value(0), "native_numeric");
    }

    #[test]
    fn rejects_display_only_as_invalid_argument_without_creating_file() {
        let dir = tempfile::tempdir().unwrap();
        let error = write_source_export_arrow(
            &display_spec(),
            dir.path(),
            "display-values",
            1,
            std::iter::empty(),
            ResultLimits {
                rows: 10,
                bytes: 1024,
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SourceArrowExportError::Rejected(FailKind::InvalidArgument(_))
        ));
        assert!(!dir.path().join("g1/display-values.arrow").exists());
    }
}
