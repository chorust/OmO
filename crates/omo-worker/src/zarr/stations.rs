//! Pure coordinate matching for WeatherNext 3 station reads.

/// A station from the caller's immutable station snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Station {
    pub id: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// Why a station could not be matched to the supplied grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnmatchedReason {
    InvalidLatitude,
    InvalidLongitude,
    BeyondMaximumDistance,
}

/// A match retains the caller's station ID even when another station uses the same cell.
#[derive(Clone, Debug, PartialEq)]
pub struct StationMatch {
    pub station_id: String,
    pub latitude: f64,
    pub longitude: f64,
    pub result: StationMatchResult,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StationMatchResult {
    Matched {
        latitude_index: usize,
        longitude_index: usize,
        grid_latitude: f64,
        /// Normalized to `[-180, 180)` for the existing map and station contract.
        grid_longitude: f64,
        distance_m: f64,
    },
    Unmatched {
        reason: UnmatchedReason,
    },
}

/// Invalid coordinate axes make the entire grid unusable, unlike invalid stations, which
/// remain in the result with a per-station reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StationMatchError {
    EmptyLatitudeAxis,
    EmptyLongitudeAxis,
    InvalidLatitudeAxis,
    InvalidLongitudeAxis,
    InvalidMaximumDistance,
}

const EARTH_MEAN_RADIUS_M: f64 = 6_371_008.8;

/// Match each station by independently choosing the nearest latitude and longitude axis values.
/// Axis ties choose the lowest index. Longitude differences are circular; distance is the
/// great-circle distance to the resulting cell, and a station exactly at the limit is accepted.
pub fn match_stations(
    stations: &[Station],
    latitudes: &[f64],
    longitudes: &[f64],
    max_distance_m: f64,
) -> Result<Vec<StationMatch>, StationMatchError> {
    if latitudes.is_empty() {
        return Err(StationMatchError::EmptyLatitudeAxis);
    }
    if longitudes.is_empty() {
        return Err(StationMatchError::EmptyLongitudeAxis);
    }
    if latitudes
        .iter()
        .any(|latitude| !latitude.is_finite() || !(-90.0..=90.0).contains(latitude))
        || !is_monotonic(latitudes)
    {
        return Err(StationMatchError::InvalidLatitudeAxis);
    }
    if longitudes.iter().any(|longitude| !longitude.is_finite()) || !is_monotonic(longitudes) {
        return Err(StationMatchError::InvalidLongitudeAxis);
    }
    if !max_distance_m.is_finite() || max_distance_m < 0.0 {
        return Err(StationMatchError::InvalidMaximumDistance);
    }

    Ok(stations
        .iter()
        .map(|station| {
            let result = if !station.latitude.is_finite()
                || !(-90.0..=90.0).contains(&station.latitude)
            {
                StationMatchResult::Unmatched {
                    reason: UnmatchedReason::InvalidLatitude,
                }
            } else if !station.longitude.is_finite() {
                StationMatchResult::Unmatched {
                    reason: UnmatchedReason::InvalidLongitude,
                }
            } else {
                let latitude_index = nearest_index(latitudes, station.latitude, |axis, point| {
                    (axis - point).abs()
                });
                let longitude_index =
                    nearest_index(longitudes, station.longitude, |axis, point| {
                        longitude_difference(axis, point)
                    });
                let grid_latitude = latitudes[latitude_index];
                let source_longitude = longitudes[longitude_index];
                let distance_m = great_circle_distance_m(
                    station.latitude,
                    station.longitude,
                    grid_latitude,
                    source_longitude,
                );
                if distance_m > max_distance_m {
                    StationMatchResult::Unmatched {
                        reason: UnmatchedReason::BeyondMaximumDistance,
                    }
                } else {
                    StationMatchResult::Matched {
                        latitude_index,
                        longitude_index,
                        grid_latitude,
                        grid_longitude: normalize_longitude(source_longitude),
                        distance_m,
                    }
                }
            };
            StationMatch {
                station_id: station.id.clone(),
                latitude: station.latitude,
                longitude: station.longitude,
                result,
            }
        })
        .collect())
}

fn is_monotonic(axis: &[f64]) -> bool {
    axis.len() < 2
        || axis.windows(2).all(|pair| pair[0] < pair[1])
        || axis.windows(2).all(|pair| pair[0] > pair[1])
}

fn nearest_index(axis: &[f64], point: f64, difference: impl Fn(f64, f64) -> f64) -> usize {
    let mut best_index = 0;
    let mut best_difference = difference(axis[0], point);
    for (index, &coordinate) in axis.iter().enumerate().skip(1) {
        let candidate = difference(coordinate, point);
        if candidate < best_difference {
            best_index = index;
            best_difference = candidate;
        }
    }
    best_index
}

fn longitude_difference(left: f64, right: f64) -> f64 {
    (left - right)
        .rem_euclid(360.0)
        .min((right - left).rem_euclid(360.0))
}
fn normalize_longitude(longitude: f64) -> f64 {
    (longitude + 180.0).rem_euclid(360.0) - 180.0
}

/// Haversine distance with the shortest periodic longitude delta.
pub fn great_circle_distance_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let delta_phi = (lat2 - lat1).to_radians();
    let delta_lambda = longitude_difference(lon1, lon2).to_radians();
    let haversine = (delta_phi / 2.0).sin().powi(2)
        + phi1.cos() * phi2.cos() * (delta_lambda / 2.0).sin().powi(2);
    2.0 * EARTH_MEAN_RADIUS_M * haversine.sqrt().clamp(0.0, 1.0).asin()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station(id: &str, latitude: f64, longitude: f64) -> Station {
        Station {
            id: id.to_owned(),
            latitude,
            longitude,
        }
    }

    fn matched(result: &StationMatch) -> (usize, usize, f64, f64, f64) {
        match result.result {
            StationMatchResult::Matched {
                latitude_index,
                longitude_index,
                grid_latitude,
                grid_longitude,
                distance_m,
            } => (
                latitude_index,
                longitude_index,
                grid_latitude,
                grid_longitude,
                distance_m,
            ),
            StationMatchResult::Unmatched { .. } => panic!("expected a matched station"),
        }
    }

    #[test]
    fn zarr_station_matching_uses_independent_axes_not_whole_grid_nearest() {
        let result = match_stations(
            &[station("s", 80.0, 5.0)],
            &[79.0, 81.0],
            &[0.0, 10.0],
            1_000_000.0,
        )
        .unwrap();
        // Independent ties choose the lowest axis indices.
        assert_eq!((matched(&result[0]).0, matched(&result[0]).1), (0, 0));
        // Whole-grid haversine matching favors the higher latitude because it makes
        // the equally distant longitude difference slightly shorter.
        let whole_grid_nearest = [(0usize, 0usize), (0, 1), (1, 0), (1, 1)]
            .into_iter()
            .min_by(|&(a_lat, a_lon), &(b_lat, b_lon)| {
                great_circle_distance_m(80.0, 5.0, [79.0, 81.0][a_lat], [0.0, 10.0][a_lon])
                    .total_cmp(&great_circle_distance_m(
                        80.0,
                        5.0,
                        [79.0, 81.0][b_lat],
                        [0.0, 10.0][b_lon],
                    ))
            })
            .unwrap();
        assert_eq!(whole_grid_nearest.0, 1);
    }

    #[test]
    fn zarr_station_matching_wraps_longitude_and_normalizes_output() {
        let stations = [
            station("east-of-seam", 0.0, 179.8),
            station("west-of-seam", 0.0, -179.8),
        ];
        let result = match_stations(&stations, &[0.0], &[179.0, 181.0], 100_000.0).unwrap();
        assert_eq!(matched(&result[0]).1, 0);
        assert_eq!(matched(&result[0]).3, 179.0);
        assert_eq!(matched(&result[1]).1, 1);
        assert_eq!(matched(&result[1]).3, -179.0);
        assert!(matched(&result[0]).4 < 100_000.0);
        assert!(matched(&result[1]).4 < 100_000.0);
    }

    #[test]
    fn zarr_station_matching_ties_choose_lowest_axis_indices() {
        let result = match_stations(
            &[station("tie", 5.0, 5.0)],
            &[10.0, 0.0],
            &[10.0, 0.0],
            1_000_000.0,
        )
        .unwrap();
        let matched = matched(&result[0]);
        assert_eq!((matched.0, matched.1), (0, 0));
    }

    #[test]
    fn zarr_station_matching_keeps_ids_for_shared_grid_and_reports_rejections() {
        let stations = [
            station("first", 1.0, 1.0),
            station("second", 1.0, 1.0),
            station("bad-lat", 91.0, 0.0),
            station("bad-lon", 0.0, f64::NAN),
            station("far", 20.0, 20.0),
        ];
        let result = match_stations(&stations, &[0.0], &[0.0], 200_000.0).unwrap();
        assert_eq!(result[0].station_id, "first");
        assert_eq!(result[1].station_id, "second");
        assert_eq!(matched(&result[0]).0, matched(&result[1]).0);
        assert_eq!(matched(&result[0]).1, matched(&result[1]).1);
        assert_eq!(
            result[2].result,
            StationMatchResult::Unmatched {
                reason: UnmatchedReason::InvalidLatitude
            }
        );
        assert_eq!(
            result[3].result,
            StationMatchResult::Unmatched {
                reason: UnmatchedReason::InvalidLongitude
            }
        );
        assert_eq!(
            result[4].result,
            StationMatchResult::Unmatched {
                reason: UnmatchedReason::BeyondMaximumDistance
            }
        );
    }

    #[test]
    fn zarr_station_matching_rejects_invalid_axes_and_maximum_distance() {
        assert_eq!(
            match_stations(&[], &[], &[0.0], 1.0),
            Err(StationMatchError::EmptyLatitudeAxis)
        );
        assert_eq!(
            match_stations(&[], &[f64::NAN], &[0.0], 1.0),
            Err(StationMatchError::InvalidLatitudeAxis)
        );
        assert_eq!(
            match_stations(&[], &[0.0, 2.0, 1.0], &[0.0], 1.0),
            Err(StationMatchError::InvalidLatitudeAxis)
        );
        assert_eq!(
            match_stations(&[], &[0.0], &[0.0, 2.0, 1.0], 1.0),
            Err(StationMatchError::InvalidLongitudeAxis)
        );
        assert_eq!(
            match_stations(&[], &[0.0], &[f64::INFINITY], 1.0),
            Err(StationMatchError::InvalidLongitudeAxis)
        );
        assert_eq!(
            match_stations(&[], &[0.0], &[0.0], f64::NAN),
            Err(StationMatchError::InvalidMaximumDistance)
        );
        let at_limit = great_circle_distance_m(0.0, 0.0, 1.0, 0.0);
        assert!(matches!(
            match_stations(&[station("edge", 1.0, 0.0)], &[0.0], &[0.0], at_limit).unwrap()[0]
                .result,
            StationMatchResult::Matched { .. }
        ));
    }
}
