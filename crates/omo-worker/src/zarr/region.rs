//! Geographic extraction from native Zarr axes without assuming axis order or direction.
use omo_protocol::map::MapBbox;

/// Extracted regional values in north-up row-major order. Missing source cells are `None`.
#[derive(Clone, Debug, PartialEq)]
pub struct Region {
    pub latitudes: Vec<f64>,
    pub longitudes: Vec<f64>,
    pub values: Vec<Option<f64>>,
    pub valid_count: u64,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RegionError {
    #[error("invalid source axes or shape")]
    InvalidSource,
    #[error("invalid geographic region")]
    InvalidRegion,
    #[error("region workset exceeds configured limit")]
    BudgetExceeded,
}

/// Select a geographic region from a row-major source array. `lat_axis` and `lon_axis`
/// refer to dimensions in `shape`; all other dimensions must be singleton. Source axes may
/// ascend or descend and need not be contiguous in the selected region. Output longitude
/// segments follow bbox order, with duplicate source indices and equivalent ±180° seam points removed.
fn normalize_lon(lon: f64) -> f64 {
    if lon == 180.0 || lon == -180.0 {
        return 180.0;
    }
    (lon + 180.0).rem_euclid(360.0) - 180.0
}
fn longitude_in_span(lon: f64, span: [f64; 2]) -> Option<f64> {
    let normalized = normalize_lon(lon);
    if normalized == 180.0 {
        if span[0] <= 180.0 && 180.0 <= span[1] {
            Some(180.0)
        } else if span[0] <= -180.0 && -180.0 <= span[1] {
            Some(-180.0)
        } else {
            None
        }
    } else if normalized >= span[0] && normalized <= span[1] {
        Some(normalized)
    } else {
        None
    }
}

/// Select north-up sorted latitude row indices and bbox-ordered `(source_col, normalized_lon)`
/// pairs inside `bbox`, removing duplicate source indices and equivalent ±180° dateline seam cells.
pub fn select_bbox_axes(
    latitudes: &[f64],
    longitudes: &[f64],
    bbox: &MapBbox,
) -> (Vec<usize>, Vec<(usize, f64)>) {
    let mut rows: Vec<usize> = latitudes
        .iter()
        .enumerate()
        .filter_map(|(i, &lat)| (lat >= bbox.lat_min && lat <= bbox.lat_max).then_some(i))
        .collect();
    rows.sort_by(|&a, &b| latitudes[b].total_cmp(&latitudes[a]));
    let mut cols: Vec<(usize, f64)> = Vec::new();
    for span in &bbox.lon_spans {
        for (i, &source_lon) in longitudes.iter().enumerate() {
            let Some(lon) = longitude_in_span(source_lon, *span) else {
                continue;
            };
            let seam_duplicate =
                lon.abs() == 180.0 && cols.iter().any(|&(_, selected)| selected.abs() == 180.0);
            if !cols.iter().any(|&(idx, _)| idx == i) && !seam_duplicate {
                cols.push((i, lon));
            }
        }
    }
    (rows, cols)
}

pub fn extract_region(
    shape: &[usize],
    lat_axis: usize,
    lon_axis: usize,
    latitudes: &[f64],
    longitudes: &[f64],
    source: &[Option<f64>],
    bbox: &MapBbox,
    max_cells: usize,
) -> Result<Region, RegionError> {
    if !bbox.is_valid() {
        return Err(RegionError::InvalidRegion);
    }
    if shape.len() < 2
        || lat_axis >= shape.len()
        || lon_axis >= shape.len()
        || lat_axis == lon_axis
        || shape[lat_axis] != latitudes.len()
        || shape[lon_axis] != longitudes.len()
        || shape
            .iter()
            .enumerate()
            .any(|(i, &n)| i != lat_axis && i != lon_axis && n != 1)
        || latitudes.is_empty()
        || longitudes.is_empty()
    {
        return Err(RegionError::InvalidSource);
    }
    let cells = shape
        .iter()
        .try_fold(1usize, |n, &extent| n.checked_mul(extent))
        .ok_or(RegionError::InvalidSource)?;
    if cells != source.len() {
        return Err(RegionError::InvalidSource);
    }
    if latitudes.iter().chain(longitudes).any(|v| !v.is_finite())
        || latitudes.iter().any(|v| !(-90.0..=90.0).contains(v))
        || longitudes.iter().any(|v| !(-360.0..=360.0).contains(v))
    {
        return Err(RegionError::InvalidSource);
    }

    let (rows, col_pairs) = select_bbox_axes(latitudes, longitudes, bbox);
    let cols: Vec<usize> = col_pairs.iter().map(|&(idx, _)| idx).collect();
    let selected_lons: Vec<f64> = col_pairs.iter().map(|&(_, lon)| lon).collect();
    if rows
        .len()
        .checked_mul(cols.len())
        .is_none_or(|n| n > max_cells)
    {
        return Err(RegionError::BudgetExceeded);
    }

    let mut strides = vec![1usize; shape.len()];
    for i in (0..shape.len().saturating_sub(1)).rev() {
        strides[i] = strides[i + 1]
            .checked_mul(shape[i + 1])
            .ok_or(RegionError::InvalidSource)?;
    }
    let mut values = Vec::with_capacity(rows.len() * cols.len());
    let (mut min, mut max, mut valid_count) = (f64::INFINITY, f64::NEG_INFINITY, 0u64);
    for &row in &rows {
        for &col in &cols {
            let index = row
                .checked_mul(strides[lat_axis])
                .and_then(|a| {
                    col.checked_mul(strides[lon_axis])
                        .and_then(|b| a.checked_add(b))
                })
                .ok_or(RegionError::InvalidSource)?;
            let value = source[index].filter(|v| v.is_finite());
            if let Some(v) = value {
                min = min.min(v);
                max = max.max(v);
                valid_count += 1;
            }
            values.push(value);
        }
    }
    Ok(Region {
        latitudes: rows.iter().map(|&i| latitudes[i]).collect(),
        longitudes: selected_lons,
        values,
        valid_count,
        min: (valid_count != 0).then_some(min),
        max: (valid_count != 0).then_some(max),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bbox(spans: Vec<[f64; 2]>) -> MapBbox {
        MapBbox {
            lat_min: -1.0,
            lat_max: 1.0,
            lon_spans: spans,
        }
    }

    #[test]
    fn extracts_reversed_latitude_and_dateline_segments_once() {
        let source = (0..12).map(|v| Some(v as f64)).collect::<Vec<_>>();
        let region = extract_region(
            &[3, 4],
            0,
            1,
            &[2.0, 0.0, -2.0],
            &[179.0, 180.0, -180.0, -179.0],
            &source,
            &bbox(vec![[179.0, 180.0], [-180.0, -179.0]]),
            8,
        )
        .unwrap();
        assert_eq!(region.latitudes, vec![0.0]);
        assert_eq!(region.longitudes, vec![179.0, 180.0, -179.0]);
        assert_eq!(region.values, vec![Some(4.0), Some(5.0), Some(7.0)]);
    }

    #[test]
    fn selects_the_dateline_seam_for_a_negative_only_span_once() {
        let region = extract_region(
            &[1, 3],
            0,
            1,
            &[0.0],
            &[180.0, -180.0, -179.0],
            &[Some(1.0), Some(2.0), Some(3.0)],
            &bbox(vec![[-180.0, -179.0]]),
            3,
        )
        .unwrap();
        assert_eq!(region.longitudes, vec![-180.0, -179.0]);
        assert_eq!(region.values, vec![Some(1.0), Some(3.0)]);
    }

    #[test]
    fn accepts_zero_to_360_source_longitudes() {
        let region = extract_region(
            &[1, 3],
            0,
            1,
            &[0.0],
            &[179.0, 180.0, 181.0],
            &[Some(1.0), Some(2.0), Some(3.0)],
            &bbox(vec![[179.0, 180.0], [-180.0, -179.0]]),
            3,
        )
        .unwrap();
        assert_eq!(region.longitudes, vec![179.0, 180.0, -179.0]);
        assert_eq!(region.values, vec![Some(1.0), Some(2.0), Some(3.0)]);
    }

    #[test]
    fn missing_and_empty_regions_have_zero_stats_and_budget_is_enforced() {
        let source = vec![None; 6];
        let bbox = bbox(vec![[0.0, 2.0]]);
        let region = extract_region(
            &[2, 3],
            0,
            1,
            &[1.0, -1.0],
            &[0.0, 1.0, 2.0],
            &source,
            &bbox,
            6,
        )
        .unwrap();
        assert_eq!(region.valid_count, 0);
        assert_eq!((region.min, region.max), (None, None));
        assert_eq!(
            extract_region(
                &[2, 3],
                0,
                1,
                &[1.0, -1.0],
                &[0.0, 1.0, 2.0],
                &source,
                &bbox,
                5
            ),
            Err(RegionError::BudgetExceeded)
        );
        let empty = extract_region(
            &[2, 3],
            0,
            1,
            &[1.0, -1.0],
            &[0.0, 1.0, 2.0],
            &source,
            &MapBbox {
                lat_min: 10.0,
                lat_max: 20.0,
                lon_spans: vec![[0.0, 1.0]],
            },
            1,
        )
        .unwrap();
        assert!(empty.values.is_empty());
        assert_eq!(empty.valid_count, 0);
    }
}
