//! Pure grid sampling and scalar colorization shared by UI and engine code.
//!
//! This module depends only on protocol-owned map coordinates and scalar slices. In particular,
//! it has no runtime, UI, or DuckDB dependencies.

use crate::mercator::{east_px, lat_of_global_y, world_px};

/// Number of entries in the shared RGBA color table.
pub const LUT_SIZE: usize = 4096;

/// A 4096-entry opaque RGBA8 color table. Non-finite values are transparent.
#[derive(Clone, Debug)]
pub struct ColorLut {
    table: [[u8; 4]; LUT_SIZE],
}

impl ColorLut {
    /// Build a color table from a palette's precomputed RGBA samples. Alpha is made opaque, as in
    /// the M2 forecast renderer; transparency is reserved for missing scalar values.
    pub fn from_rgba_table(mut table: [[u8; 4]; LUT_SIZE]) -> Self {
        for color in &mut table {
            color[3] = 255;
        }
        Self { table }
    }

    /// `count >= 2` evenly spaced `[r, g, b]` samples from the low to the high end of the table.
    pub fn legend_stops(&self, count: usize) -> Vec<[u8; 3]> {
        let count = count.max(2);
        (0..count)
            .map(|i| {
                let color = self.table[i * (LUT_SIZE - 1) / (count - 1)];
                [color[0], color[1], color[2]]
            })
            .collect()
    }

    /// Color `value` over `[min, max]`, clamping to the domain. Non-finite values are transparent.
    /// A degenerate, inverted, or non-finite domain maps finite values to the palette midpoint.
    pub fn color(&self, value: f32, min: f64, max: f64) -> [u8; 4] {
        if !value.is_finite() {
            return [0, 0, 0, 0];
        }
        let t = if max > min && min.is_finite() && max.is_finite() {
            ((f64::from(value) - min) / (max - min)).clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.table[(t * (LUT_SIZE - 1) as f64).round() as usize]
    }
}

const O1280_N: usize = 1280;
const O1280_ROWS: usize = 2 * O1280_N;
const O1280_POINTS: u32 = 6_599_680;

const fn o1280_nx_const(y: usize) -> u32 {
    let mirror = (2 * O1280_N - 1) - y;
    let m = if y < mirror { y } else { mirror };
    20 + 4 * m as u32
}

const fn build_o1280_offsets() -> [u32; O1280_ROWS + 1] {
    let mut offsets = [0u32; O1280_ROWS + 1];
    let mut y = 0usize;
    while y < O1280_ROWS {
        offsets[y + 1] = offsets[y] + o1280_nx_const(y);
        y += 1;
    }
    offsets
}

const O1280_ROW_OFFSETS: [u32; O1280_ROWS + 1] = build_o1280_offsets();

/// Row geometry for the ECMWF O1280 reduced Gaussian grid.
///
/// These coordinates follow the Float32 producer rule used by the engine's O1280 grid: 2560
/// north-to-south rows, `nx(y) = 20 + 4 * min(y, 2559 - y)`, and Float32 Gaussian latitudes.
pub struct O1280;

impl O1280 {
    /// Number of dense O1280 scalar values.
    pub const fn points() -> u32 {
        O1280_POINTS
    }

    /// Number of north-to-south Gaussian rows.
    pub const fn rows() -> usize {
        O1280_ROWS
    }

    /// Longitude count in row `y`.
    pub fn nx(y: usize) -> u32 {
        assert!(y < O1280_ROWS, "O1280 row {y} is outside 0..{O1280_ROWS}");
        o1280_nx_const(y)
    }

    /// Dense value offset of row `y`.
    pub fn row_offset(y: usize) -> u32 {
        assert!(y < O1280_ROWS, "O1280 row {y} is outside 0..{O1280_ROWS}");
        O1280_ROW_OFFSETS[y]
    }

    /// Float32 latitude of row `y`, from north to south.
    pub fn lat_of_row(y: usize) -> f32 {
        assert!(y < O1280_ROWS, "O1280 row {y} is outside 0..{O1280_ROWS}");
        o1280_lat_f32(y)
    }

    /// Row with the nearest Float32 Gaussian latitude. Exact ties select the northern row.
    pub fn row_near_lat(lat: f64) -> usize {
        if !lat.is_finite() {
            return 0;
        }
        if lat >= f64::from(o1280_lat_f32(0)) {
            return 0;
        }
        if lat <= f64::from(o1280_lat_f32(O1280_ROWS - 1)) {
            return O1280_ROWS - 1;
        }
        let mut lo = 0usize;
        let mut hi = O1280_ROWS - 1;
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if f64::from(o1280_lat_f32(mid)) >= lat {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let d_lo = (f64::from(o1280_lat_f32(lo)) - lat).abs();
        let d_hi = (f64::from(o1280_lat_f32(hi)) - lat).abs();
        if d_lo < d_hi || (d_lo == d_hi && lo < hi) {
            lo
        } else {
            hi
        }
    }
}

fn o1280_dy_f32() -> f32 {
    let denominator = (2.0f32 * O1280_N as f32) + 0.5;
    180.0f32 / denominator
}

fn o1280_lat_f32(y: usize) -> f32 {
    let dy = o1280_dy_f32();
    let scaled = (O1280_N as f32 - y as f32 - 1.0) * dy;
    scaled + (dy / 2.0)
}

/// O1280 scanline-separable trapezoid-bilinear sampler over a dense value slice.
#[derive(Clone, Copy)]
pub struct TrapezoidBilinear<'a> {
    values: &'a [f32],
}

impl<'a> TrapezoidBilinear<'a> {
    /// Create a sampler over exactly one dense O1280 field.
    pub fn new(values: &'a [f32]) -> Self {
        assert_eq!(
            values.len(),
            O1280::points() as usize,
            "dense O1280 values expected"
        );
        Self { values }
    }

    /// Sample global pixel `(gx, gy)` at zoom `z`.
    pub fn sample(&self, z: u8, gx: u64, gy: u64) -> f32 {
        sample_o1280(self.values, z, gx, gy)
    }

    /// Fill values for pixels `gx0 .. gx0 + out.len()` in global pixel row `gy`.
    pub fn sample_row(&self, z: u8, gy: u64, gx0: u64, out: &mut [f32]) {
        if gy >= world_px(z) {
            out.fill(f32::NAN);
            return;
        }
        let rows = bracket_o1280_rows(lat_of_global_y(z, gy));
        for (offset, slot) in out.iter_mut().enumerate() {
            *slot = sample_o1280_with_rows(self.values, rows, z, gx0 + offset as u64);
        }
    }
}

/// Sample one pixel of a dense O1280 field (`values` has `O1280::points()` entries).
pub fn sample_o1280(values: &[f32], z: u8, gx: u64, gy: u64) -> f32 {
    if gy >= world_px(z) {
        return f32::NAN;
    }
    sample_o1280_with_rows(values, bracket_o1280_rows(lat_of_global_y(z, gy)), z, gx)
}

/// Regular lon/lat grid geometry, with row 0 at the north edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegularGridGeometry {
    pub lat_top: f64,
    pub lon_west: f64,
    pub dlat: f64,
    pub dlon: f64,
    pub nx: usize,
    pub ny: usize,
}

impl RegularGridGeometry {
    /// True when the longitude axis spans the full `360°` globe periodically.
    pub fn is_global_lon(self) -> bool {
        self.nx >= 2 && self.dlon > 0.0 && ((self.nx as f64) * self.dlon - 360.0).abs() <= 1e-4
    }

    /// Bilinear value at `(lat, lon)`, or NaN outside the grid or where a contributing corner is
    /// missing. Full-globe longitude grids wrap periodically across the antimeridian.
    pub fn sample(self, values: &[f32], lat: f64, lon: f64) -> f32 {
        if self.nx == 0
            || self.ny == 0
            || values.len() < self.nx.saturating_mul(self.ny)
            || self.dlat <= 0.0
            || self.dlon <= 0.0
            || !lat.is_finite()
            || !lon.is_finite()
        {
            return f32::NAN;
        }
        let fy = (self.lat_top - lat) / self.dlat;
        let max_y = (self.ny - 1) as f64;
        if !(0.0..=max_y).contains(&fy) {
            return f32::NAN;
        }
        let (y0, y1, ty) = if self.ny == 1 {
            (0, 0, 0.0)
        } else {
            let y0 = (fy.floor() as usize).min(self.ny - 2);
            (y0, y0 + 1, fy - y0 as f64)
        };
        let delta_lon = (lon - self.lon_west).rem_euclid(360.0);
        let fx = delta_lon / self.dlon;
        let (x0, x1, tx) = if self.is_global_lon() {
            let x0 = (fx.floor() as usize) % self.nx;
            let x1 = (x0 + 1) % self.nx;
            (x0, x1, fx - fx.floor())
        } else {
            let max_x = (self.nx - 1) as f64;
            if !(0.0..=max_x).contains(&fx) {
                return f32::NAN;
            }
            if self.nx == 1 {
                (0, 0, 0.0)
            } else {
                let x0 = (fx.floor() as usize).min(self.nx - 2);
                (x0, x0 + 1, fx - x0 as f64)
            }
        };
        let at = |y: usize, x: usize| values[y * self.nx + x];
        let north = lerp(at(y0, x0), at(y0, x1), tx);
        if y0 == y1 {
            return north;
        }
        let south = lerp(at(y1, x0), at(y1, x1), tx);
        lerp(north, south, ty)
    }

    /// Sample global pixel `(gx, gy)` at zoom `z`, wrapping `gx` with integer arithmetic.
    pub fn sample_global_px(self, values: &[f32], z: u8, gx: u64, gy: u64) -> f32 {
        let world = world_px(z);
        if gy >= world {
            return f32::NAN;
        }
        let wrapped_gx = gx & (world - 1);
        let lon = ((wrapped_gx as f64 + 0.5) / world as f64) * 360.0 - 180.0;
        self.sample(values, lat_of_global_y(z, gy), lon)
    }

    /// Fill a row of global pixels, computing its latitude once and wrapping longitude by integer
    /// pixel address so adjacent tile requests sample the same coordinates.
    pub fn sample_global_px_row(self, values: &[f32], z: u8, gy: u64, gx0: u64, out: &mut [f32]) {
        let world = world_px(z);
        if gy >= world {
            out.fill(f32::NAN);
            return;
        }
        let lat = lat_of_global_y(z, gy);
        for (offset, slot) in out.iter_mut().enumerate() {
            let wrapped_gx = (gx0 + offset as u64) & (world - 1);
            let lon = ((wrapped_gx as f64 + 0.5) / world as f64) * 360.0 - 180.0;
            *slot = self.sample(values, lat, lon);
        }
    }
}

/// `v0 + (v1 - v0) t`, skipping a neighbour that has zero weight so a NaN there is harmless.
fn lerp(v0: f32, v1: f32, t: f64) -> f32 {
    if t <= 0.0 {
        v0
    } else if t >= 1.0 {
        v1
    } else if v0.is_nan() || v1.is_nan() {
        f32::NAN
    } else {
        (f64::from(v0) + (f64::from(v1) - f64::from(v0)) * t) as f32
    }
}

/// The two Gaussian rows bracketing `lat` and the weight of the southern one.
fn bracket_o1280_rows(lat: f64) -> (usize, usize, f64) {
    let last = O1280::rows() - 1;
    let top = f64::from(O1280::lat_of_row(0));
    let bottom = f64::from(O1280::lat_of_row(last));
    if lat >= top {
        return (0, 0, 0.0);
    }
    if lat <= bottom {
        return (last, last, 0.0);
    }
    let near = O1280::row_near_lat(lat);
    let y0 = if f64::from(O1280::lat_of_row(near)) >= lat {
        near
    } else {
        near - 1
    };
    let y1 = y0 + 1;
    let lat0 = f64::from(O1280::lat_of_row(y0));
    let lat1 = f64::from(O1280::lat_of_row(y1));
    (y0, y1, (lat0 - lat) / (lat0 - lat1))
}

fn sample_o1280_in_row(values: &[f32], y: usize, east: u64, world: u64) -> f32 {
    let nx = O1280::nx(y) as usize;
    let offset = O1280::row_offset(y) as usize;
    let position = (east as f64 + 0.5) * nx as f64 / world as f64;
    let c0 = (position.floor() as usize).min(nx - 1);
    let frac = position - c0 as f64;
    let c1 = (c0 + 1) % nx;
    lerp(values[offset + c0], values[offset + c1], frac)
}

fn sample_o1280_with_rows(values: &[f32], rows: (usize, usize, f64), z: u8, gx: u64) -> f32 {
    let world = world_px(z);
    let east = east_px(z, gx & (world - 1));
    let north = sample_o1280_in_row(values, rows.0, east, world);
    if rows.0 == rows.1 {
        return north;
    }
    lerp(
        north,
        sample_o1280_in_row(values, rows.1, east, world),
        rows.2,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trapezoid_bilinear_samples_a_linear_latitude_field_and_wraps_x() {
        let mut values = vec![0.0f32; O1280::points() as usize];
        for y in 0..O1280::rows() {
            let start = O1280::row_offset(y) as usize;
            let end = start + O1280::nx(y) as usize;
            values[start..end].fill(O1280::lat_of_row(y));
        }

        let sampler = TrapezoidBilinear::new(&values);
        let z = 7;
        let world = world_px(z);
        for gy in (world / 5..world * 4 / 5).step_by(37) {
            let expected = lat_of_global_y(z, gy);
            let sample = sampler.sample(z, 12_345 % world, gy);
            assert!((f64::from(sample) - expected).abs() < 5e-3);
            assert_eq!(
                sampler.sample(z, 12_345 % world, gy).to_bits(),
                sampler.sample(z, 12_345 % world + world, gy).to_bits()
            );
        }
        assert!(sampler.sample(z, 0, world).is_nan());
    }

    #[test]
    fn regular_grid_bilinear_handles_edges_missing_values_and_global_wrap() {
        let local = RegularGridGeometry {
            lat_top: 10.0,
            lon_west: 20.0,
            dlat: 1.0,
            dlon: 1.0,
            nx: 3,
            ny: 3,
        };
        let values = [0.0, 1.0, 2.0, 10.0, 11.0, 12.0, 20.0, 21.0, 22.0];
        assert_eq!(local.sample(&values, 10.0, 20.0), 0.0);
        assert_eq!(local.sample(&values, 8.0, 22.0), 22.0);
        assert_eq!(local.sample(&values, 9.5, 20.5), 5.5);
        assert!(local.sample(&values, 11.0, 21.0).is_nan());

        let missing = [f32::NAN, 1.0, 2.0, 3.0];
        let two_by_two = RegularGridGeometry {
            lat_top: 1.0,
            lon_west: 0.0,
            dlat: 1.0,
            dlon: 1.0,
            nx: 2,
            ny: 2,
        };
        assert!(two_by_two.sample(&missing, 0.5, 0.5).is_nan());
        assert_eq!(two_by_two.sample(&missing, 0.0, 0.0), 2.0);

        let global = RegularGridGeometry {
            lat_top: lat_of_global_y(2, 0),
            lon_west: -180.0,
            dlat: 1.0,
            dlon: 90.0,
            nx: 4,
            ny: 1,
        };
        let values = [0.0, 1.0, 2.0, 3.0];
        assert!(global.is_global_lon());
        assert_eq!(global.sample(&values, global.lat_top, 135.0), 1.5);
        assert_eq!(
            global.sample_global_px(&values, 2, 0, 0).to_bits(),
            global
                .sample_global_px(&values, 2, world_px(2), 0)
                .to_bits()
        );
    }

    #[test]
    fn rgba_lut_uses_4096_entries_rounds_and_transparents_missing_values() {
        let mut table = [[0u8; 4]; LUT_SIZE];
        for (index, color) in table.iter_mut().enumerate() {
            *color = [index as u8, (index >> 4) as u8, (index >> 8) as u8, 7];
        }
        let lut = ColorLut::from_rgba_table(table);
        assert_eq!(lut.color(0.0, 0.0, 1.0), [0, 0, 0, 255]);
        assert_eq!(lut.color(0.5, 0.0, 1.0), [0, 128, 8, 255]);
        assert_eq!(lut.color(2.0, 0.0, 1.0), lut.color(1.0, 0.0, 1.0));
        assert_eq!(lut.color(f32::NAN, 0.0, 1.0), [0, 0, 0, 0]);
        assert_eq!(lut.color(0.25, 3.0, 3.0), lut.color(0.5, 0.0, 1.0));
        assert_eq!(lut.legend_stops(1).len(), 2);
    }
}
