LOAD './target/omo-probe-extensions/omo-artifacts/duckice/0.3.2/github-release-unsigned/linux_arm64/duckice.duckdb_extension';
SET TimeZone = 'UTC';

SELECT init_time, lead_time_sec, valid_time, latitude, longitude, statistic,
       value::DOUBLE AS value, units, snapshot_id
FROM read_icechunk(
    'https://google-weathernext3.r2.dynamical.org/google-weathernext3-forecast-15-day-0-1-degree-virtual/v0.2.0.icechunk',
    variable := 'wind_speed_100m',
    statistic := 'mean',
    init_time := TIMESTAMPTZ '2026-12-22 00:00:00+00',
    min_lead_hours := 1,
    lead_hours := 1,
    latitude := 34.3,
    longitude := 108.9,
    match := 'nearest',
    execution_timeout_sec := 25
);
