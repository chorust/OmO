//! Worker-resident forecast fields (`data-model.md` §4): dense O1280 values plus the
//! revision-wide statistics that keep colors uniform across tiles (`FR-010`).

use omo_protocol::map::{FieldStats, MapBbox, SourceLayout};

use super::raster::{FieldSampler, O1280Sampler, RegularGrid, RegularSampler};
use crate::grid::reduced_gaussian::O1280;

/// Scalar values for a cached forecast field (`O1280` reduced Gaussian or `RegularGrid` lon/lat);
/// `NAN` marks cells that were not loaded or that the source reports as missing.
#[derive(Clone, Debug)]
pub enum GridValues {
    O1280Dense(Vec<f32>),
    Regular(RegularGrid),
}

impl GridValues {
    pub fn o1280_empty() -> Self {
        Self::O1280Dense(vec![f32::NAN; O1280::points() as usize])
    }

    /// Map a north-up geographic extraction onto the engine's regular-grid representation.
    /// Axis coordinates must describe one regular grid; dateline-spanning longitudes are
    /// unwrapped in their supplied order before spacing is checked.
    pub fn from_region_axes(
        latitudes: &[f64],
        longitudes: &[f64],
        values: &[Option<f64>],
        unit: &str,
    ) -> Result<(Self, FieldStats), &'static str> {
        let cells = latitudes
            .len()
            .checked_mul(longitudes.len())
            .ok_or("region dimensions overflow")?;
        if cells != values.len() {
            return Err("region values do not match axes");
        }
        if latitudes.is_empty() || longitudes.is_empty() {
            let grid = RegularGrid {
                lat_top: latitudes.first().copied().unwrap_or(0.0),
                lon_west: longitudes.first().copied().unwrap_or(0.0),
                dlat: 1.0,
                dlon: 1.0,
                nx: longitudes.len(),
                ny: latitudes.len(),
                values: Vec::new(),
            };
            return Ok((Self::Regular(grid), compute_stats(&[], unit)));
        }
        if latitudes.iter().any(|v| !v.is_finite()) || longitudes.iter().any(|v| !v.is_finite()) {
            return Err("region axes must be finite");
        }
        let dlat = regular_spacing(latitudes, false, 90.0)
            .ok_or("latitude axis is not north-up regular")?;
        let unwrapped = unwrap_longitudes(longitudes)?;
        let dlon = regular_spacing(&unwrapped, true, 360.0)
            .ok_or("longitude axis is not eastward regular")?;
        let converted = values
            .iter()
            .map(|value| {
                value
                    .filter(|v| v.is_finite())
                    .map_or(f32::NAN, |v| v as f32)
            })
            .collect::<Vec<_>>();
        let stats = compute_stats(&converted, unit);
        Ok((
            Self::Regular(RegularGrid {
                lat_top: latitudes[0],
                lon_west: unwrapped[0],
                dlat,
                dlon,
                nx: longitudes.len(),
                ny: latitudes.len(),
                values: converted,
            }),
            stats,
        ))
    }

    pub fn as_slice(&self) -> &[f32] {
        match self {
            Self::O1280Dense(values) => values,
            Self::Regular(grid) => &grid.values,
        }
    }

    pub fn as_mut_slice(&mut self) -> &mut [f32] {
        match self {
            Self::O1280Dense(values) => values,
            Self::Regular(grid) => &mut grid.values,
        }
    }

    pub fn get(&self, flat: u32) -> f32 {
        self.as_slice()[flat as usize]
    }

    pub fn sampler(&self) -> FieldSampler<'_> {
        match self {
            Self::O1280Dense(values) => FieldSampler::O1280(O1280Sampler::new(values)),
            Self::Regular(grid) => FieldSampler::Regular(RegularSampler::new(grid)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CachedField {
    pub field_id: String,
    pub entry_id: String,
    pub reference_time_utc: String,
    pub valid_time_utc: String,
    pub variable: String,
    pub unit: String,
    pub source_layout: SourceLayout,
    pub source_object: String,
    pub object_version: Option<String>,
    /// Region that was actually requested; cells outside it stay `NAN`.
    pub coverage: MapBbox,
    pub values: GridValues,
    pub stats: FieldStats,
}

impl CachedField {
    /// Resident size in bytes (for memory accounting and tests).
    pub fn resident_bytes(&self) -> usize {
        std::mem::size_of_val(self.values.as_slice())
    }
}

fn regular_spacing(axis: &[f64], ascending: bool, coordinate_limit: f64) -> Option<f64> {
    if axis.len() < 2 {
        return Some(1.0);
    }
    let first = axis[1] - axis[0];
    if !first.is_finite() || (ascending && first <= 0.0) || (!ascending && first >= 0.0) {
        return None;
    }
    let step = first.abs();
    let tolerance = (step.abs().max(1.0) * 1e-9).max(f64::from(f32::EPSILON) * coordinate_limit);
    axis.windows(2)
        .all(|pair| {
            let delta = pair[1] - pair[0];
            (delta.abs() - step).abs() <= tolerance
                && if ascending { delta > 0.0 } else { delta < 0.0 }
        })
        .then_some(step)
}

fn unwrap_longitudes(axis: &[f64]) -> Result<Vec<f64>, &'static str> {
    let mut result = Vec::with_capacity(axis.len());
    result.push(axis[0]);
    for &lon in &axis[1..] {
        let mut unwrapped = lon;
        while unwrapped <= *result.last().unwrap() - 180.0 {
            unwrapped += 360.0;
        }
        while unwrapped > *result.last().unwrap() + 180.0 {
            unwrapped -= 360.0;
        }
        result.push(unwrapped);
    }
    Ok(result)
}

/// Minimum, maximum and finite-cell count over a value slice.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_dateline_region_to_north_up_regular_grid_and_stats() {
        let (values, stats) = GridValues::from_region_axes(
            &[1.0, 0.0],
            &[179.0, -180.0, -179.0],
            &[Some(2.0), None, Some(4.0), Some(6.0), Some(8.0), Some(10.0)],
            "K",
        )
        .unwrap();
        let GridValues::Regular(grid) = values else {
            panic!("expected regular grid")
        };
        assert_eq!(
            (grid.lat_top, grid.lon_west, grid.dlat, grid.dlon),
            (1.0, 179.0, 1.0, 1.0)
        );
        assert_eq!(grid.values[0], 2.0);
        assert!(grid.values[1].is_nan());
        assert_eq!(&grid.values[2..], &[4.0, 6.0, 8.0, 10.0]);
        assert_eq!((stats.valid_count, stats.min, stats.max), (5, 2.0, 10.0));
    }

    #[test]
    fn maps_float32_rounded_zarr_axes() {
        let latitudes = [37.9_f64, 37.8, 37.7].map(|value| f64::from(value as f32));
        let longitudes = [237.0_f64, 237.1, 237.2].map(|value| {
            let value = f64::from(value as f32);
            (value + 180.0).rem_euclid(360.0) - 180.0
        });
        let (values, _) =
            GridValues::from_region_axes(&latitudes, &longitudes, &[Some(1.0); 9], "K").unwrap();
        let GridValues::Regular(grid) = values else {
            panic!("expected regular grid")
        };
        assert_eq!((grid.nx, grid.ny), (3, 3));
        assert!((grid.dlat - 0.1).abs() < 0.0001);
        assert!((grid.dlon - 0.1).abs() < 0.0001);
        assert_eq!(grid.values, vec![1.0; 9]);
    }

    #[test]
    fn rejects_nonuniform_grid_and_empty_mapping_has_zero_stats() {
        assert!(
            GridValues::from_region_axes(&[1.0, 0.0], &[0.0, 1.0, 3.0], &[Some(1.0); 6], "K")
                .is_err()
        );
        let (values, stats) = GridValues::from_region_axes(&[], &[0.0], &[], "K").unwrap();
        assert!(values.as_slice().is_empty());
        assert_eq!((stats.valid_count, stats.min, stats.max), (0, 0.0, 0.0));
    }
}

pub fn compute_stats(values: &[f32], unit: &str) -> FieldStats {
    let mut valid_count = 0u64;
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for &value in values {
        if value.is_finite() {
            valid_count += 1;
            min = min.min(value);
            max = max.max(value);
        }
    }
    if valid_count == 0 {
        return FieldStats {
            valid_count: 0,
            min: 0.0,
            max: 0.0,
            unit: unit.to_owned(),
        };
    }
    FieldStats {
        valid_count,
        min: f64::from(min),
        max: f64::from(max),
        unit: unit.to_owned(),
    }
}

/// Bounded LRU of loaded fields: at most [`FieldCache::CAPACITY`] (`<= 53 MB` resident).
#[derive(Debug, Default)]
pub struct FieldCache {
    /// Least recently used first.
    entries: Vec<CachedField>,
}

impl FieldCache {
    pub const CAPACITY: usize = 2;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Insert a field (replacing any field with the same id), evicting the least recently used
    /// entry when over capacity. Returns the evicted `field_id`s.
    pub fn insert(&mut self, field: CachedField) -> Vec<String> {
        self.entries
            .retain(|entry| entry.field_id != field.field_id);
        self.entries.push(field);
        let mut evicted = Vec::new();
        while self.entries.len() > Self::CAPACITY {
            evicted.push(self.entries.remove(0).field_id);
        }
        evicted
    }

    /// Look up a field and mark it most recently used.
    pub fn get(&mut self, field_id: &str) -> Option<&CachedField> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.field_id == field_id)?;
        let entry = self.entries.remove(index);
        self.entries.push(entry);
        self.entries.last()
    }

    /// Look up without changing recency.
    pub fn peek(&self, field_id: &str) -> Option<&CachedField> {
        self.entries.iter().find(|entry| entry.field_id == field_id)
    }

    pub fn remove(&mut self, field_id: &str) -> bool {
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.field_id == field_id)
        else {
            return false;
        };
        self.entries.remove(index);
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}
