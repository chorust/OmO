//! UI-free M1 host state: catalog loading, station CSV import session,
//! match Arrow decoding, and v2 export sidecar assembly.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use arrow::array::{Array, Float64Array, StringArray};
use arrow_ipc::reader::FileReader;
use omo_project::stations::{
    ColumnMapping, RowIssue, StationSnapshot,
    import::{
        ImportError, ParsedTable, confirm, import_csv, import_csv_with_delimiter, write_canonical,
    },
};
use omo_protocol::{
    map::MapRunSelector,
    series::{
        CatalogDocument, CatalogEntry, DataLayout, GridSpec, ICECHUNK_LAYOUT_KIND,
        IcechunkCatalogItem, IcechunkLayout, IcechunkVariableItem, Product, Readiness, RunSelector,
        SeriesResultBody, Variable, validate_anonymous_https_url,
    },
    utc::parse_utc_rfc3339,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub type CatalogFile = CatalogDocument;

pub fn load_catalog() -> Result<CatalogFile, String> {
    let mut candidates = Vec::new();
    if let Some(explicit) = env::var_os("OMOBENCH_CATALOG") {
        candidates.push(PathBuf::from(explicit));
    }
    candidates.push(PathBuf::from("catalog/products.json"));
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("catalog/products.json"));
        candidates.push(dir.join("../catalog/products.json"));
        candidates.push(dir.join("../../catalog/products.json"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../catalog/products.json"));

    for path in candidates {
        if path.is_file() {
            let text = fs::read_to_string(&path)
                .map_err(|error| format!("cannot read catalog {}: {error}", path.display()))?;
            return CatalogDocument::parse(&text)
                .map_err(|error| format!("invalid catalog {}: {error}", path.display()));
        }
    }
    Err("catalog/products.json not found".into())
}

#[derive(Clone, Debug, PartialEq)]
pub struct StationImportDraft {
    pub orig_path: String,
    pub orig_bytes: Vec<u8>,
    pub imported_at_utc: String,
    pub delimiter: Option<u8>,
    pub ambiguous_delimiter: bool,
    pub parsed: Option<ParsedTable>,
    pub mapping: ColumnMapping,
    pub issues: Vec<RowIssue>,
    pub error: Option<String>,
    pub large_file_confirmed: bool,
}

impl StationImportDraft {
    pub fn from_path(path: &Path, now_utc: &str) -> Self {
        let orig_path = path.to_string_lossy().into_owned();
        match fs::read(path) {
            Ok(bytes) => Self::from_bytes(orig_path, bytes, now_utc),
            Err(error) => Self {
                orig_path,
                orig_bytes: Vec::new(),
                imported_at_utc: now_utc.to_owned(),
                delimiter: None,
                ambiguous_delimiter: false,
                parsed: None,
                mapping: empty_mapping(),
                issues: Vec::new(),
                error: Some(format!("Cannot read file: {error}")),
                large_file_confirmed: false,
            },
        }
    }

    pub fn from_bytes(orig_path: String, orig_bytes: Vec<u8>, now_utc: &str) -> Self {
        let mut draft = Self {
            orig_path: orig_path.clone(),
            orig_bytes,
            imported_at_utc: now_utc.to_owned(),
            delimiter: None,
            ambiguous_delimiter: false,
            parsed: None,
            mapping: empty_mapping(),
            issues: Vec::new(),
            error: None,
            large_file_confirmed: false,
        };
        match import_csv(&draft.orig_bytes, &orig_path, now_utc) {
            Ok(parsed) => {
                draft.delimiter = Some(parsed.delimiter);
                draft.mapping = parsed.proposed_mapping.clone();
                draft.parsed = Some(parsed);
                draft.revalidate();
            }
            Err(ImportError::AmbiguousDelimiter) => {
                draft.ambiguous_delimiter = true;
                draft.error = Some(
                    "Both comma and semicolon delimiters appear consistently. Choose the delimiter below."
                        .into(),
                );
            }
            Err(error) => {
                draft.error = Some(format_import_error(&error));
            }
        }
        draft
    }

    pub fn set_delimiter(&mut self, delimiter: u8) {
        self.delimiter = Some(delimiter);
        self.ambiguous_delimiter = false;
        self.error = None;
        self.issues.clear();
        match import_csv_with_delimiter(
            &self.orig_bytes,
            &self.orig_path,
            &self.imported_at_utc,
            delimiter,
        ) {
            Ok(parsed) => {
                self.mapping = parsed.proposed_mapping.clone();
                self.parsed = Some(parsed);
                self.revalidate();
            }
            Err(error) => {
                self.parsed = None;
                self.error = Some(format_import_error(&error));
            }
        }
    }

    pub fn set_mapping(&mut self, mapping: ColumnMapping) {
        self.mapping = mapping;
        self.revalidate();
    }

    pub fn headers(&self) -> &[String] {
        self.parsed
            .as_ref()
            .map(|parsed| parsed.headers.as_slice())
            .unwrap_or(&[])
    }

    pub fn mapping_complete(&self) -> bool {
        !self.mapping.id.is_empty() && !self.mapping.lat.is_empty() && !self.mapping.lon.is_empty()
    }

    pub fn exceeds_large_warning(&self) -> bool {
        self.parsed
            .as_ref()
            .is_some_and(ParsedTable::exceeds_large_warning)
    }

    pub fn needs_large_confirmation(&self) -> bool {
        self.exceeds_large_warning() && !self.large_file_confirmed
    }

    pub fn large_warning_message(&self) -> Option<String> {
        let count = self.parsed.as_ref()?.data_rows.len();
        if count > omo_project::stations::import::LARGE_STATION_WARNING_THRESHOLD {
            Some(format!(
                "Warning: CSV contains {count} stations (> 1,000). Confirm large import to proceed."
            ))
        } else {
            None
        }
    }

    pub fn can_confirm(&self) -> bool {
        self.parsed.is_some()
            && self.mapping_complete()
            && self.issues.is_empty()
            && self.error.is_none()
            && !self.needs_large_confirmation()
    }

    pub fn confirm_and_write(&self, app_data: &Path) -> Result<(StationSnapshot, PathBuf), String> {
        let Some(parsed) = &self.parsed else {
            return Err(self
                .error
                .clone()
                .unwrap_or_else(|| "No parsed CSV is ready.".into()));
        };
        let snapshot = confirm(
            parsed,
            self.mapping.clone(),
            &self.orig_path,
            &self.orig_bytes,
            &self.imported_at_utc,
        )
        .map_err(|error| format_import_error(&error))?;
        let canonical_path = write_canonical(&snapshot, &app_data.join("stations"))
            .map_err(|error| format_import_error(&error))?;
        Ok((snapshot, canonical_path))
    }

    fn revalidate(&mut self) {
        self.issues.clear();
        let Some(parsed) = &self.parsed else {
            return;
        };
        if !self.mapping_complete() {
            self.error = Some("Map all required columns: id, latitude, longitude.".into());
            return;
        }
        self.error = None;
        match confirm(
            parsed,
            self.mapping.clone(),
            &self.orig_path,
            &self.orig_bytes,
            &self.imported_at_utc,
        ) {
            Ok(_) => {}
            Err(ImportError::Rows(issues)) => {
                self.issues = issues;
            }
            Err(error) => {
                self.error = Some(format_import_error(&error));
            }
        }
    }
}

fn empty_mapping() -> ColumnMapping {
    ColumnMapping {
        id: String::new(),
        lat: String::new(),
        lon: String::new(),
        name: None,
        elevation: None,
    }
}

fn format_import_error(error: &ImportError) -> String {
    match error {
        ImportError::Encoding { byte_offset } => {
            format!("File is not valid UTF-8 at byte offset {byte_offset}.")
        }
        ImportError::Empty => "CSV file has no data rows.".into(),
        ImportError::NoHeader => "CSV file has no header row.".into(),
        ImportError::AmbiguousDelimiter => {
            "Both comma and semicolon delimiters are plausible; choose one.".into()
        }
        ImportError::MappingIncomplete => {
            "Required mapping incomplete (need id, latitude, longitude).".into()
        }
        ImportError::Rows(issues) => format!("{} row validation issue(s) found.", issues.len()),
        ImportError::Io(message) => format!("I/O error: {message}"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StationMatchInfo {
    pub station_id: String,
    pub status: String,
    pub reason: String,
    pub grid_lat: Option<f64>,
    pub grid_lon: Option<f64>,
    pub distance_m: Option<f64>,
}

pub fn read_matches_arrow(path: &Path) -> Result<Vec<StationMatchInfo>, String> {
    let file = fs::File::open(path)
        .map_err(|error| format!("cannot open matches Arrow {}: {error}", path.display()))?;
    let reader = FileReader::try_new(file, None)
        .map_err(|error| format!("invalid matches Arrow {}: {error}", path.display()))?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|error| format!("Arrow batch error: {error}"))?;
        let station_id = string_col(&batch, "station_id")?;
        let status = string_col(&batch, "status")?;
        let reason = string_col(&batch, "reason")?;
        let grid_lat = f64_col(&batch, "grid_lat")?;
        let grid_lon = f64_col(&batch, "grid_lon")?;
        let distance_m = f64_col(&batch, "distance_m")?;

        for row in 0..batch.num_rows() {
            rows.push(StationMatchInfo {
                station_id: station_id.value(row).to_owned(),
                status: status.value(row).to_owned(),
                reason: if reason.is_null(row) {
                    String::new()
                } else {
                    reason.value(row).to_owned()
                },
                grid_lat: (!grid_lat.is_null(row)).then(|| grid_lat.value(row)),
                grid_lon: (!grid_lon.is_null(row)).then(|| grid_lon.value(row)),
                distance_m: (!distance_m.is_null(row)).then(|| distance_m.value(row)),
            });
        }
    }
    Ok(rows)
}

fn string_col<'a>(
    batch: &'a arrow::array::RecordBatch,
    name: &str,
) -> Result<&'a StringArray, String> {
    let col = batch
        .column_by_name(name)
        .ok_or_else(|| format!("missing `{name}` column"))?;
    col.as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| format!("column `{name}` is not Utf8"))
}

fn f64_col<'a>(
    batch: &'a arrow::array::RecordBatch,
    name: &str,
) -> Result<&'a Float64Array, String> {
    let col = batch
        .column_by_name(name)
        .ok_or_else(|| format!("missing `{name}` column"))?;
    col.as_any()
        .downcast_ref::<Float64Array>()
        .ok_or_else(|| format!("column `{name}` is not Float64"))
}

pub fn build_m1_sidecar_json(
    stations_sha256: Option<&str>,
    station_count: usize,
    entry: &CatalogEntry,
    catalog_version: &str,
    series: Option<&SeriesResultBody>,
    sql_query: Option<&str>,
) -> Value {
    let run_year = series.and_then(|body| {
        let prefix = body.run.reference_time_utc.get(..4)?;
        prefix
            .chars()
            .all(|ch| ch.is_ascii_digit())
            .then_some(prefix)
    });
    let attribution = entry
        .attribution
        .iter()
        .map(|line| match run_year {
            Some(year) => line.replace("<run year>", year),
            None => line.clone(),
        })
        .collect::<Vec<_>>();
    let mut catalog_meta = json!({
        "entry_id": entry.id,
        "version": catalog_version,
    });
    if let (Some(icechunk), Some(map)) = (&entry.icechunk_layout, catalog_meta.as_object_mut()) {
        if let Some(catalog_url) = &icechunk.catalog_url {
            map.insert("stac_catalog_url".into(), json!(catalog_url));
        }
        if let Some(collection_id) = &icechunk.collection_id {
            map.insert("stac_collection_id".into(), json!(collection_id));
        }
        if let Some(statistic) = &icechunk.statistic {
            map.insert("statistic".into(), json!(statistic));
        }
    }
    json!({
        "stations": stations_sha256.map(|sha| json!({
            "sha256": sha,
            "count": station_count,
        })),
        "catalog": catalog_meta,
        "run": series.map(|body| {
            let object_version = body
                .run
                .meta_etag
                .as_deref()
                .or_else(|| body.scan_metrics.get("version_token").and_then(Value::as_str))
                .or_else(|| body.scan_metrics.get("snapshot_id").and_then(Value::as_str));
            let mut run = json!({
                "reference_time_utc": body.run.reference_time_utc,
                "cycle": body.run.cycle,
                "object_url": body.run.object_url,
                "object_version": object_version,
            });
            if entry.layout.kind == omo_protocol::series::ICECHUNK_LAYOUT_KIND
                && let Some(map) = run.as_object_mut()
            {
                map.insert("snapshot_id".into(), json!(object_version));
                if let Some(statistic) = entry
                    .icechunk_layout
                    .as_ref()
                    .and_then(|layout| layout.statistic.as_deref())
                {
                    map.insert("statistic".into(), json!(statistic));
                }
            }
            run
        }),
        "window": series.map(|body| json!({
            "requested": body.effective_window.requested,
            "effective": body.effective_window.effective,
            "truncated": body.effective_window.truncated,
        })),
        "plan": series.map(|body| body.plan.as_str()).unwrap_or("G"),
        "query": sql_query,
        "attribution": attribution,
    })
}

pub fn now_utc_iso() -> String {
    omo_protocol::utc::now_utc_rfc3339()
}

/// `YYYY-MM-DDTHH:MM:SSZ` plus whole hours, in the same format.
pub fn add_hours_iso(iso: &str, hours: u32) -> Option<String> {
    let bytes = iso.as_bytes();
    if bytes.len() != 20 || bytes[10] != b'T' || bytes[19] != b'Z' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| iso.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let secs = omo_protocol::utc::days_from_civil(year, month, day) * 86_400
        + hour * 3600
        + minute * 60
        + second
        + i64::from(hours) * 3600;
    Some(omo_protocol::utc::format_utc_rfc3339(secs))
}

/// Clamp a lead-time view window to the received (effective) range.
/// Returns the clamped window and whether it differed from the request.
pub fn clamp_view_window(view: [u32; 2], effective: [u32; 2]) -> ([u32; 2], bool) {
    let start = view[0].clamp(effective[0], effective[1]);
    let end = view[1].clamp(start, effective[1]);
    ([start, end], [start, end] != view)
}

/// Most stations the chart pivot carries (the M0 plot cap).
pub const MAX_PIVOT_STATIONS: usize = 20;

fn sql_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Column label per station: its name, or its id; duplicates fall back to `name (id)`.
pub fn station_labels(stations: &[(String, Option<String>)]) -> Vec<String> {
    let base = |(id, name): &(String, Option<String>)| {
        name.as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id)
            .to_owned()
    };
    let labels = stations.iter().map(base).collect::<Vec<_>>();
    stations
        .iter()
        .zip(&labels)
        .map(|((id, _), label)| {
            if labels.iter().filter(|other| *other == label).count() > 1 {
                format!("{label} ({id})")
            } else {
                label.clone()
            }
        })
        .collect()
}

/// One column per station over the run's valid times, restricted to the lead window.
/// Capped at [`MAX_PIVOT_STATIONS`] columns.
pub fn pivot_series_sql(
    stations: &[(String, Option<String>)],
    run_time: &str,
    window: [u32; 2],
) -> String {
    let stations = &stations[..stations.len().min(MAX_PIVOT_STATIONS)];
    let mut sql = String::from("SELECT * FROM station_series");
    let mut predicates = Vec::new();
    if let (Some(from), Some(to)) = (
        add_hours_iso(run_time, window[0]),
        add_hours_iso(run_time, window[1]),
    ) {
        predicates.push(format!(
            "valid_time >= {} AND valid_time <= {}",
            sql_string(&from),
            sql_string(&to)
        ));
    }
    let ids = stations
        .iter()
        .map(|(id, _)| sql_string(id))
        .collect::<Vec<_>>();
    if !ids.is_empty() {
        predicates.push(format!("station_id IN ({})", ids.join(", ")));
    }
    if !predicates.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&predicates.join(" AND "));
    }
    sql.push_str(" ORDER BY station_id, variable, valid_time");
    sql
}

pub fn selected_zarr_run(
    runs: &[omo_protocol::series::ZarrCandidateRun],
    index: Option<usize>,
) -> Option<&omo_protocol::series::ZarrCandidateRun> {
    index
        .and_then(|index| runs.get(index))
        .or_else(|| runs.first())
}

// ---- Icechunk & STAC UI-free host helpers -----------------------------------------------

pub const DEFAULT_STAC_CATALOG_URL: &str = "https://stac.dynamical.org/catalog.json";
pub const DEFAULT_ICECHUNK_STATISTICS: &[&str] = &["mean", "p10", "p25", "p50", "p75", "p90"];

fn sanitize_entry_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "var".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn validate_anonymous_https_input(uri: &str, field: &str) -> Result<String, String> {
    let trimmed = uri.trim();
    validate_anonymous_https_url(trimmed, field)?;
    Ok(trimmed.to_owned())
}

/// Apply current UI overrides (`snapshot_id`, `statistic`) to an Icechunk catalog entry.
pub fn apply_icechunk_overrides(
    entry: &CatalogEntry,
    snapshot_id: &str,
    statistic: &str,
) -> CatalogEntry {
    let mut out = entry.clone();
    if let Some(layout) = out.icechunk_layout.as_mut() {
        let snap = snapshot_id.trim();
        if !snap.is_empty() {
            layout.snapshot_id = Some(snap.to_owned());
        }
        let stat = statistic.trim();
        if !stat.is_empty()
            && (layout.statistic.is_some() || !layout.available_statistics.is_empty())
        {
            layout.statistic = Some(stat.to_owned());
        }
    }
    out
}

/// Parse an optional UTC `init_time` input string into a `SeriesRequest` `RunSelector`.
pub fn parse_icechunk_run_selector(init_time_input: &str) -> Result<RunSelector, String> {
    let trimmed = init_time_input.trim();
    if trimmed.is_empty() {
        return Ok(RunSelector::latest_complete());
    }
    if !trimmed.ends_with('Z') || parse_utc_rfc3339(trimmed).is_none() {
        return Err(format!(
            "Init time must be empty (latest_complete) or RFC 3339 UTC ending in Z (e.g. 2026-04-12T00:00:00Z), got `{trimmed}`."
        ));
    }
    Ok(RunSelector::explicit(trimmed.to_owned()))
}

/// Parse an optional UTC `init_time` input string into a `MapRunSelector`.
pub fn parse_icechunk_map_run_selector(init_time_input: &str) -> Result<MapRunSelector, String> {
    let trimmed = init_time_input.trim();
    if trimmed.is_empty() {
        return Ok(MapRunSelector::LatestComplete);
    }
    MapRunSelector::parse(trimmed)
}

/// Construct a validated `CatalogEntry` from a discovered STAC collection and variable.
pub fn build_stac_catalog_entry(
    catalog_url: &str,
    collection: &IcechunkCatalogItem,
    variable: &IcechunkVariableItem,
    preferred_statistic: Option<&str>,
) -> Result<CatalogEntry, String> {
    let catalog_url = validate_anonymous_https_input(catalog_url, "STAC catalog URL")?;
    let collection_id = collection
        .collection_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "STAC collection is missing collection_id.".to_owned())?;
    let var_name = variable
        .variable
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "STAC variable item has no variable name.".to_owned())?;

    let is_5d = variable
        .dimensions
        .iter()
        .any(|dim| dim.eq_ignore_ascii_case("statistic"));
    let available_statistics = if is_5d {
        DEFAULT_ICECHUNK_STATISTICS
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let statistic = if is_5d {
        Some(
            preferred_statistic
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("mean")
                .to_owned(),
        )
    } else {
        None
    };

    let (use_repo_uri, stac_url, stac_col) = match collection.repo_uri.as_deref() {
        Some(uri) => match validate_anonymous_https_input(uri, "repo_uri") {
            Ok(valid) => (Some(valid), None, None),
            Err(_) => (
                None,
                Some(catalog_url.clone()),
                Some(collection_id.to_owned()),
            ),
        },
        None => (
            None,
            Some(catalog_url.clone()),
            Some(collection_id.to_owned()),
        ),
    };
    let base = use_repo_uri.clone().unwrap_or(catalog_url);
    let first_lead_h = if is_5d { 1 } else { 0 };
    let mut cycles = BTreeMap::new();
    for cycle in ["00", "06", "12", "18"] {
        cycles.insert(cycle.to_owned(), if is_5d { 360 } else { 384 });
    }
    let title = collection
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(collection_id);
    let mut attribution = vec![format!("STAC Icechunk: {title} ({collection_id})")];
    if let Some(license) = collection
        .license
        .as_deref()
        .filter(|l| !l.trim().is_empty())
    {
        attribution.push(format!("License: {license}"));
    }

    let entry = CatalogEntry {
        id: format!(
            "stac.{}.{}",
            sanitize_entry_token(collection_id),
            sanitize_entry_token(var_name)
        ),
        is_default: false,
        product: Product {
            provider: "STAC / Icechunk".to_owned(),
            model: title.to_owned(),
            open_meteo_domain: String::new(),
        },
        variable: Variable {
            name: var_name.to_owned(),
            unit: variable
                .units
                .as_deref()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or("unknown")
                .to_owned(),
            label: var_name.to_owned(),
        },
        layout: DataLayout {
            kind: ICECHUNK_LAYOUT_KIND.to_owned(),
            base,
            latest: String::new(),
            object: String::new(),
            meta: String::new(),
        },
        archive_layout: None,
        icechunk_layout: Some(IcechunkLayout {
            repo_uri: use_repo_uri,
            catalog_url: stac_url,
            collection_id: stac_col,
            snapshot_id: None,
            statistic,
            available_statistics,
            first_lead_h,
            lead_steps: Vec::new(),
            default_init_time_utc: None,
        }),
        zarr_layout: None,
        spatial_layout: None,
        grid: GridSpec {
            kind: "regular_latlon".to_owned(),
            duckomo_domain: String::new(),
            points: 0,
            nx: None,
            ny: None,
            lat0: None,
            lon0: None,
            dlat: None,
            dlon: None,
        },
        cycles,
        default_window_h: [first_lead_h, 72],
        max_distance_m: 30_000,
        attribution,
    };
    entry
        .validate_icechunk_dynamic()
        .map_err(|error| error.to_string())?;
    Ok(entry)
}

/// Construct a validated `CatalogEntry` from a direct anonymous `https://` Icechunk repository URI.
pub fn build_direct_icechunk_entry(
    repo_uri: &str,
    variable: &str,
    statistic: Option<&str>,
) -> Result<CatalogEntry, String> {
    let uri = validate_anonymous_https_input(repo_uri, "Icechunk repository URI")?;
    let var_name = variable.trim();
    if var_name.is_empty()
        || var_name
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err("Variable name must not be empty or contain whitespace.".to_owned());
    }
    let stat = statistic
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref s) = stat
        && s.bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err("Statistic must not contain whitespace.".to_owned());
    }
    let available_statistics = if let Some(ref s) = stat {
        let mut list: Vec<String> = DEFAULT_ICECHUNK_STATISTICS
            .iter()
            .map(|v| (*v).to_owned())
            .collect();
        if !list.iter().any(|v| v == s) {
            list.push(s.clone());
        }
        list
    } else {
        Vec::new()
    };
    let host = uri
        .strip_prefix("https://")
        .unwrap_or(&uri)
        .split('/')
        .next()
        .unwrap_or("icechunk");
    let first_lead_h = if stat.is_some() { 1 } else { 0 };
    let mut cycles = BTreeMap::new();
    for cycle in ["00", "06", "12", "18"] {
        cycles.insert(cycle.to_owned(), 384);
    }
    let entry = CatalogEntry {
        id: format!(
            "icechunk.{}.{}",
            sanitize_entry_token(host),
            sanitize_entry_token(var_name)
        ),
        is_default: false,
        product: Product {
            provider: "Direct Icechunk".to_owned(),
            model: host.to_owned(),
            open_meteo_domain: String::new(),
        },
        variable: Variable {
            name: var_name.to_owned(),
            unit: "unknown".to_owned(),
            label: var_name.to_owned(),
        },
        layout: DataLayout {
            kind: ICECHUNK_LAYOUT_KIND.to_owned(),
            base: uri.clone(),
            latest: String::new(),
            object: String::new(),
            meta: String::new(),
        },
        archive_layout: None,
        icechunk_layout: Some(IcechunkLayout {
            repo_uri: Some(uri.clone()),
            catalog_url: None,
            collection_id: None,
            snapshot_id: None,
            statistic: stat,
            available_statistics,
            first_lead_h,
            lead_steps: Vec::new(),
            default_init_time_utc: None,
        }),
        zarr_layout: None,
        spatial_layout: None,
        grid: GridSpec {
            kind: "regular_latlon".to_owned(),
            duckomo_domain: String::new(),
            points: 0,
            nx: None,
            ny: None,
            lat0: None,
            lon0: None,
            dlat: None,
            dlon: None,
        },
        cycles,
        default_window_h: [first_lead_h, 72],
        max_distance_m: 30_000,
        attribution: vec![format!("Icechunk repository: {uri}")],
    };
    entry
        .validate_icechunk_dynamic()
        .map_err(|error| error.to_string())?;
    Ok(entry)
}

/// Human-readable catalog entry summary for the Series panel.
pub fn format_catalog_summary(
    entry: &CatalogEntry,
    readiness: Option<&Readiness>,
    init_time_override: &str,
    snapshot_override: &str,
    statistic_override: &str,
) -> String {
    let state = match readiness {
        None => "Checking readiness…".to_owned(),
        Some(Readiness::Ready { run }) => {
            let snap = run
                .meta_etag
                .as_deref()
                .filter(|_| entry.layout.kind == ICECHUNK_LAYOUT_KIND)
                .map(|s| format!(" · snapshot {s}"))
                .unwrap_or_default();
            format!(
                "Ready · latest complete run {} ({} cycle, {} h horizon){snap}",
                run.reference_time_utc, run.cycle, run.horizon_h
            )
        }
        Some(Readiness::NotReady { reason, detail }) => {
            format!("Not ready: {reason:?} — {detail}")
        }
    };
    let cycles = entry
        .cycles
        .iter()
        .map(|(cycle, horizon)| format!("{cycle}Z→{horizon} h"))
        .collect::<Vec<_>>()
        .join(", ");

    if let Some(ice) = &entry.icechunk_layout {
        let source = if let Some(uri) = &ice.repo_uri {
            format!("Icechunk repo: {uri}")
        } else {
            format!(
                "STAC: {} @ {}",
                ice.collection_id.as_deref().unwrap_or("?"),
                ice.catalog_url.as_deref().unwrap_or("?")
            )
        };
        let mut details = vec![source];
        let stat = if !statistic_override.trim().is_empty() {
            Some(statistic_override.trim())
        } else {
            ice.statistic.as_deref()
        };
        if let Some(stat) = stat {
            details.push(format!("5D statistic: {stat}"));
        }
        if !init_time_override.trim().is_empty() {
            details.push(format!("Init override: {}", init_time_override.trim()));
        }
        if !snapshot_override.trim().is_empty() {
            details.push(format!("Snapshot pin: {}", snapshot_override.trim()));
        }
        return format!(
            "{} {} · {} ({})\n{}\nHorizons: {}\n{}\n{}",
            entry.product.provider,
            entry.product.model,
            entry.variable.label,
            entry.variable.unit,
            details.join(" · "),
            cycles,
            state,
            entry.attribution.join("\n"),
        );
    }

    format!(
        "{} {} · {} ({})\nTime steps: hourly to 90 h, 3-hourly to 144 h, 6-hourly after\nHorizons: {}\n{}\n{}",
        entry.product.provider,
        entry.product.model,
        entry.variable.label,
        entry.variable.unit,
        cycles,
        state,
        entry.attribution.join("\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sidecar_v2_populates_object_version_and_substitutes_run_year() {
        let catalog = load_catalog().unwrap();
        let entry = catalog.default_entry().unwrap();
        let body = SeriesResultBody {
            result_ref: json!({"id": "series-1"}),
            parquet_path: "/tmp/series-1.parquet".into(),
            matches_ref: json!({"id": "series-1-matches"}),
            plot_ref: None,
            run: omo_protocol::series::ForecastRun {
                reference_time_utc: "2026-11-23T06:00:00Z".into(),
                cycle: "06".into(),
                horizon_h: 144,
                valid_times: vec!["2026-11-23T06:00:00Z".into()],
                object_url: "s3://openmeteo/data_run/ecmwf_ifs/2026/11/23/0600Z/temperature_2m.om"
                    .into(),
                meta_etag: None,
            },
            effective_window: omo_protocol::series::EffectiveWindow {
                requested: [0, 168],
                effective: [0, 144],
                truncated: true,
            },
            plan: "G".into(),
            scan_metrics: json!({"version_token": "12345|2026-11-23T06:30:00Z"}),
            zarr: None,
        };
        let sidecar =
            build_m1_sidecar_json(Some("abc"), 10, entry, &catalog.version, Some(&body), None);
        assert_eq!(
            sidecar
                .pointer("/run/object_version")
                .and_then(Value::as_str),
            Some("12345|2026-11-23T06:30:00Z")
        );
        let attribution = sidecar["attribution"].as_array().unwrap();
        assert!(
            attribution
                .iter()
                .all(|line| !line.as_str().unwrap().contains("<run year>"))
        );
        assert!(
            attribution
                .iter()
                .any(|line| line.as_str().unwrap().contains("Copyright © 2026"))
        );
    }

    #[test]
    fn sidecar_v2_records_icechunk_snapshot_id_and_statistic() {
        let catalog = load_catalog().unwrap();
        let entry = catalog
            .entry_by_id("weathernext3_15d_010.wind_speed_100m")
            .expect("shipped WN3 catalog entry");
        let body = SeriesResultBody {
            result_ref: json!({"id": "series-ice-1"}),
            parquet_path: "/tmp/series-ice-1.parquet".into(),
            matches_ref: json!({"id": "series-ice-1-matches"}),
            plot_ref: None,
            run: omo_protocol::series::ForecastRun {
                reference_time_utc: "2026-12-20T00:00:00Z".into(),
                cycle: "00".into(),
                horizon_h: 360,
                valid_times: vec!["2026-12-20T01:00:00Z".into()],
                object_url: "https://google-weathernext3.r2.dynamical.org/google-weathernext3-forecast-15-day-0-1-degree-virtual/v0.2.0.icechunk".into(),
                meta_etag: Some("D3ERK9HN9P2DR69XSN00".into()),
            },
            effective_window: omo_protocol::series::EffectiveWindow {
                requested: [1, 72],
                effective: [1, 72],
                truncated: false,
            },
            plan: "Icechunk".into(),
            scan_metrics: json!({"snapshot_id": "D3ERK9HN9P2DR69XSN00", "statistic": "mean"}),
            zarr: None,
        };
        let sidecar =
            build_m1_sidecar_json(Some("abc"), 2, entry, &catalog.version, Some(&body), None);
        assert_eq!(
            sidecar.pointer("/run/snapshot_id").and_then(Value::as_str),
            Some("D3ERK9HN9P2DR69XSN00")
        );
        assert_eq!(
            sidecar.pointer("/run/statistic").and_then(Value::as_str),
            Some("mean")
        );
        assert_eq!(
            sidecar
                .pointer("/catalog/statistic")
                .and_then(Value::as_str),
            Some("mean")
        );
        assert_eq!(
            sidecar.pointer("/plan").and_then(Value::as_str),
            Some("Icechunk")
        );
    }

    #[test]
    fn large_station_csv_requires_explicit_confirmation() {
        let mut csv = String::from("id,lat,lon\n");
        for i in 0..1_001 {
            csv.push_str(&format!("S{i},35.0,120.0\n"));
        }
        let mut draft = StationImportDraft::from_bytes(
            "large.csv".into(),
            csv.into_bytes(),
            "2026-11-23T00:00:00Z",
        );
        assert!(draft.exceeds_large_warning());
        assert!(draft.needs_large_confirmation());
        assert!(!draft.can_confirm());
        draft.large_file_confirmed = true;
        assert!(draft.can_confirm());
    }

    #[test]
    fn add_hours_crosses_days_and_months() {
        assert_eq!(
            add_hours_iso("2026-11-23T06:00:00Z", 0).as_deref(),
            Some("2026-11-23T06:00:00Z")
        );
        assert_eq!(
            add_hours_iso("2026-11-23T06:00:00Z", 72).as_deref(),
            Some("2026-11-26T06:00:00Z")
        );
        assert_eq!(
            add_hours_iso("2026-02-27T18:00:00Z", 48).as_deref(),
            Some("2026-03-01T18:00:00Z")
        );
        assert_eq!(add_hours_iso("garbage", 1), None);
    }

    #[test]
    fn view_window_is_clamped_inside_the_received_range() {
        assert_eq!(clamp_view_window([0, 72], [0, 144]), ([0, 72], false));
        assert_eq!(clamp_view_window([0, 168], [0, 144]), ([0, 144], true));
        assert_eq!(clamp_view_window([200, 300], [0, 144]), ([144, 144], true));
    }

    #[test]
    fn pivot_sql_labels_station_columns_and_limits_window() {
        let stations = vec![
            ("A1".to_owned(), Some("Alpha".to_owned())),
            ("B2".to_owned(), None),
            ("C'3".to_owned(), Some("Alpha".to_owned())),
        ];
        let sql = pivot_series_sql(&stations, "2026-11-23T06:00:00Z", [0, 72]);
        assert!(sql.contains("station_id IN ('A1', 'B2', 'C''3')"));
        assert!(sql.contains("valid_time >= '2026-11-23T06:00:00Z'"));
        assert!(sql.contains("valid_time <= '2026-11-26T06:00:00Z'"));
        assert!(sql.starts_with("SELECT * FROM station_series"));
        assert!(sql.ends_with("ORDER BY station_id, variable, valid_time"));
    }

    #[test]
    fn chart_query_preserves_nine_column_metric_identity_and_provenance() {
        let sql = pivot_series_sql(&[("S1".into(), None)], "2026-11-23T06:00:00Z", [0, 72]);
        assert!(sql.starts_with("SELECT * FROM station_series"));
        assert!(sql.contains("station_id IN ('S1')"));
        assert!(sql.contains("ORDER BY station_id, variable, valid_time"));
        assert!(!sql.contains("max(value)"));
        assert!(!sql.contains("statistic"));
    }

    #[test]
    fn default_zarr_run_selection_pins_first_discovered_run_ref() {
        use omo_protocol::series::{ForecastRun, ZarrCandidateRun};
        use omo_protocol::zarr::RunRef;

        let runs = vec![ZarrCandidateRun {
            run: ForecastRun {
                reference_time_utc: "2026-11-23T06:00:00Z".into(),
                cycle: "06".into(),
                horizon_h: 360,
                valid_times: vec![],
                object_url: "https://example.invalid/run".into(),
                meta_etag: None,
            },
            run_ref: Some(RunRef("pinned-run-ref".into())),
        }];
        assert_eq!(
            selected_zarr_run(&runs, None).and_then(|run| run.run_ref.clone()),
            Some(RunRef("pinned-run-ref".into()))
        );
    }

    #[test]
    fn pivot_sql_caps_the_number_of_station_columns() {
        let stations = (0..30)
            .map(|index| (format!("S{index}"), None))
            .collect::<Vec<_>>();
        let sql = pivot_series_sql(&stations, "2026-11-23T06:00:00Z", [0, 6]);
        assert_eq!(sql.matches("'S").count(), MAX_PIVOT_STATIONS);
    }

    #[test]
    fn catalog_loads_default_entry() {
        let catalog = load_catalog().unwrap();
        let def = catalog.default_entry().unwrap();
        assert_eq!(def.id, "ecmwf_ifs.temperature_2m");
    }

    #[test]
    fn station_import_draft_detects_issues_and_writes_canonical_on_valid_csv() {
        let dir = tempdir().unwrap();
        let bad = StationImportDraft::from_bytes(
            "bad.csv".into(),
            b"id,lat,lon\n,95.0,abc\n1,39.9,116.4\n1,40.0,116.5\n".to_vec(),
            "2026-11-23T08:00:00Z",
        );
        assert!(!bad.can_confirm());
        assert_eq!(bad.issues.len(), 4);

        let good = StationImportDraft::from_bytes(
            "good.csv".into(),
            b"id,lat,lon,name\nA1,39.9,116.4,\xE5\x8C\x97\xE4\xBA\xAC\n".to_vec(),
            "2026-11-23T08:00:00Z",
        );
        assert!(good.can_confirm());
        let (snap, path) = good.confirm_and_write(dir.path()).unwrap();
        assert_eq!(snap.rows.len(), 1);
        assert!(path.exists());
    }

    #[test]
    fn icechunk_stac_direct_entry_builders_overrides_and_selectors() {
        let collection_5d = IcechunkCatalogItem {
            catalog_url: DEFAULT_STAC_CATALOG_URL.into(),
            collection_id: Some("google-weathernext3-forecast-15-day-0-1-degree-virtual".into()),
            version: Some("0.2.0".into()),
            title: Some("WeatherNext 3 15d 0.1deg".into()),
            repo_uri: Some(
                "https://google-weathernext3.r2.dynamical.org/wn3/v0.2.0.icechunk".into(),
            ),
            license: Some("CC-BY-4.0".into()),
            grid_hint: Some("0.1deg".into()),
            time_axes: vec!["init_time".into(), "lead_time".into()],
            status: "ok".into(),
            reason: None,
        };
        let var_5d = IcechunkVariableItem {
            variable: Some("wind_speed_100m".into()),
            dimensions: vec![
                "init_time".into(),
                "statistic".into(),
                "lead_time".into(),
                "y".into(),
                "x".into(),
            ],
            units: Some("m/s".into()),
            status: "ok".into(),
            reason: None,
        };
        let entry_5d = build_stac_catalog_entry(
            DEFAULT_STAC_CATALOG_URL,
            &collection_5d,
            &var_5d,
            Some("p75"),
        )
        .unwrap();
        assert_eq!(entry_5d.layout.kind, ICECHUNK_LAYOUT_KIND);
        assert_eq!(entry_5d.grid.points, 0);
        entry_5d.validate_icechunk_dynamic().unwrap();
        let ice_5d = entry_5d.icechunk_layout.as_ref().unwrap();
        assert_eq!(ice_5d.statistic.as_deref(), Some("p75"));
        assert!(ice_5d.available_statistics.iter().any(|s| s == "p90"));

        // Applying UI overrides updates snapshot_id and 5D statistic.
        let overridden = apply_icechunk_overrides(&entry_5d, "SNAP_XYZ", "p90");
        overridden.validate_icechunk_dynamic().unwrap();
        let ov_ice = overridden.icechunk_layout.as_ref().unwrap();
        assert_eq!(ov_ice.snapshot_id.as_deref(), Some("SNAP_XYZ"));
        assert_eq!(ov_ice.statistic.as_deref(), Some("p90"));

        // Direct Icechunk URI builder validates anonymous HTTPS (incl. fragments and secret params).
        let direct = build_direct_icechunk_entry(
            "https://data.dynamical.org/noaa/gfs/forecast/v0.2.7.icechunk",
            "temperature_2m",
            None,
        )
        .unwrap();
        assert_eq!(direct.layout.kind, ICECHUNK_LAYOUT_KIND);
        assert_eq!(direct.grid.points, 0);
        direct.validate_icechunk_dynamic().unwrap();
        assert!(direct.icechunk_layout.as_ref().unwrap().statistic.is_none());
        assert!(
            build_direct_icechunk_entry("http://insecure.example/repo.icechunk", "t2m", None)
                .is_err()
        );
        assert!(
            build_direct_icechunk_entry("https://u:p@example.test/repo.icechunk", "t2m", None)
                .is_err()
        );
        assert!(
            build_direct_icechunk_entry(
                "https://example.test/repo.icechunk?token=secret",
                "t2m",
                None
            )
            .is_err()
        );
        assert!(
            build_direct_icechunk_entry("https://example.test/repo.icechunk#frag", "t2m", None)
                .is_err()
        );

        // Run selectors parse empty as latest_complete and validate RFC 3339 Z.
        assert_eq!(
            parse_icechunk_run_selector("  ").unwrap(),
            RunSelector::latest_complete()
        );
        assert_eq!(
            parse_icechunk_run_selector("2025-01-01T00:00:00Z").unwrap(),
            RunSelector::explicit("2025-01-01T00:00:00Z")
        );
        assert!(parse_icechunk_run_selector("2025-01-01 00:00:00").is_err());
        assert_eq!(
            parse_icechunk_map_run_selector("").unwrap(),
            MapRunSelector::LatestComplete
        );
        assert_eq!(
            parse_icechunk_map_run_selector("2025-01-01T00:00:00Z").unwrap(),
            MapRunSelector::Explicit("2025-01-01T00:00:00Z".into())
        );

        // Summary text for Icechunk entries omits ECMWF hourly cadence text and displays Icechunk details.
        let summary =
            format_catalog_summary(&overridden, None, "2026-12-20T00:00:00Z", "SNAP_XYZ", "p90");
        assert!(!summary.contains("hourly to 90 h"));
        assert!(summary.contains("5D statistic: p90"));
        assert!(summary.contains("Snapshot pin: SNAP_XYZ"));
        assert!(summary.contains("Init override: 2026-12-20T00:00:00Z"));
    }
}
