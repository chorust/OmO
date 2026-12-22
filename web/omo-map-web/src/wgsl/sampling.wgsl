// Multi-CRS target-grid coordinate helpers used by Sample nodes.
const PI: f32 = 3.141592653589793;
const MAX_LAT: f32 = 85.05112878;
struct TargetGrid { width: u32, height: u32, zoom: f32, center_lon: f32, center_lat: f32 };
struct RegularGrid { west: f32, south: f32, east: f32, north: f32, width: u32, height: u32, lat_ascending: u32 };
struct MercatorTile { z: u32, x: u32, y: u32, width: u32, height: u32 };

fn wrap_lon(lon: f32) -> f32 { return ((lon + 180.0) - floor((lon + 180.0) / 360.0) * 360.0) - 180.0; }
fn target_to_lonlat(grid: TargetGrid, pixel: vec2<u32>) -> vec2<f32> {
    let world = 256.0 * exp2(grid.zoom);
    let cx = (wrap_lon(grid.center_lon) + 180.0) / 360.0 * world;
    let cy = (1.0 - asinh(tan(clamp(grid.center_lat, -MAX_LAT, MAX_LAT) * PI / 180.0)) / PI) * world / 2.0;
    let x = cx + f32(pixel.x) - f32(grid.width) / 2.0;
    let y = cy + f32(pixel.y) - f32(grid.height) / 2.0;
    let lon = wrap_lon(x / world * 360.0 - 180.0);
    let lat = clamp(atan(sinh(PI * (1.0 - 2.0 * y / world))) * 180.0 / PI, -MAX_LAT, MAX_LAT);
    return vec2<f32>(lon, lat);
}
fn sample_regular_uv(grid: RegularGrid, lonlat: vec2<f32>) -> vec2<f32> {
    let span = select(grid.east - grid.west, grid.east + 360.0 - grid.west, grid.east < grid.west);
    let shifted = ((lonlat.x - grid.west) - floor((lonlat.x - grid.west) / 360.0) * 360.0);
    let u = clamp(shifted / span, 0.0, 1.0) * f32(grid.width - 1u);
    let lat_fraction = (lonlat.y - grid.south) / (grid.north - grid.south);
    let v = select(lat_fraction, 1.0 - lat_fraction, grid.lat_ascending != 0u) * f32(grid.height - 1u);
    return vec2<f32>(u, clamp(v, 0.0, f32(grid.height - 1u)));
}
fn sample_web_mercator_tile(tile: MercatorTile, lonlat: vec2<f32>) -> vec2<f32> {
    let n = exp2(f32(tile.z));
    let x = (lonlat.x + 180.0) / 360.0 * n - f32(tile.x);
    let y = (1.0 - asinh(tan(clamp(lonlat.y, -MAX_LAT, MAX_LAT) * PI / 180.0)) / PI) / 2.0 * n - f32(tile.y);
    return vec2<f32>(x * f32(tile.width), y * f32(tile.height));
}
// ECMWF O1280 reduced Gaussian grid geometry matching crates/omo-protocol/src/grid_math.rs.
const O1280_N: u32 = 1280u;
const O1280_ROWS: u32 = 2560u;
const O1280_POINTS: u32 = 6599680u;

struct O1280RowBracket {
    y0: u32,
    y1: u32,
    ty: f32,
};

fn o1280_nx(y: u32) -> u32 {
    let clamped = min(y, O1280_ROWS - 1u);
    let m = min(clamped, (O1280_ROWS - 1u) - clamped);
    return 20u + 4u * m;
}

fn o1280_row_offset(y: u32) -> u32 {
    let clamped = min(y, O1280_ROWS);
    if (clamped <= O1280_N) {
        return clamped * (18u + 2u * clamped);
    }
    let rem = O1280_ROWS - clamped;
    return O1280_POINTS - rem * (18u + 2u * rem);
}

fn o1280_lat(y: u32) -> f32 {
    let clamped = min(y, O1280_ROWS - 1u);
    let dy = 180.0 / (2.0 * f32(O1280_N) + 0.5);
    return (f32(O1280_N) - f32(clamped) - 1.0) * dy + dy * 0.5;
}

fn bracket_o1280_rows(lat: f32) -> O1280RowBracket {
    let last = O1280_ROWS - 1u;
    if (lat >= o1280_lat(0u)) {
        return O1280RowBracket(0u, 0u, 0.0);
    }
    if (lat <= o1280_lat(last)) {
        return O1280RowBracket(last, last, 0.0);
    }
    var lo = 0u;
    var hi = last;
    while (lo + 1u < hi) {
        let mid = (lo + hi) >> 1u;
        if (o1280_lat(mid) >= lat) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let lat0 = o1280_lat(lo);
    let lat1 = o1280_lat(hi);
    let ty = clamp((lat0 - lat) / max(lat0 - lat1, 1e-6), 0.0, 1.0);
    return O1280RowBracket(lo, hi, ty);
}

fn o1280_row_column(lon: f32, y: u32) -> f32 {
    let east_lon = lon - floor(lon / 360.0) * 360.0;
    return (east_lon / 360.0) * f32(o1280_nx(y));
}

fn sample_o1280_uv(lonlat: vec2<f32>, row_start: u32, row_end: u32) -> vec2<f32> {
    let bracket = bracket_o1280_rows(lonlat.y);
    let row_f = clamp(f32(bracket.y0) + bracket.ty, f32(row_start), f32(row_end));
    let nearest_row = clamp(u32(round(row_f)), row_start, row_end);
    let column = o1280_row_column(lonlat.x, nearest_row);
    return vec2<f32>(column, row_f - f32(row_start));
}
