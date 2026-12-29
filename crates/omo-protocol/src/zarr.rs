//! Shared protocol types for the fixed WeatherNext 3 statistics source.
//!
//! These types describe choices and source identity; credentials and network clients stay in
//! `omo-worker`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::utc::{format_utc_rfc3339, parse_utc_rfc3339};

pub const ZARR_STATISTICS_ROOT: &str = "gs://weathernext_3_0_0_statistics/zarr/predictions.zarr";
pub const REQ_ZARR_CACHE: &str = "zarr_cache";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum ZarrGroup {
    #[serde(rename = "res_0p1")]
    Res0p1,
    #[serde(rename = "res_0p05")]
    Res0p05,
}

impl ZarrGroup {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Res0p1 => "res_0p1",
            Self::Res0p05 => "res_0p05",
        }
    }

    pub const fn entry_id(self) -> &'static str {
        match self {
            Self::Res0p1 => "wn3_zarr.res_0p1",
            Self::Res0p05 => "wn3_zarr.res_0p05",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZarrStatistic {
    Mean,
    P10,
    P25,
    P50,
    P75,
    P90,
}

impl ZarrStatistic {
    pub const ALL: [Self; 6] = [
        Self::Mean,
        Self::P10,
        Self::P25,
        Self::P50,
        Self::P75,
        Self::P90,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mean => "mean",
            Self::P10 => "p10",
            Self::P25 => "p25",
            Self::P50 => "p50",
            Self::P75 => "p75",
            Self::P90 => "p90",
        }
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Mean => "_mean",
            Self::P10 => "_p10",
            Self::P25 => "_p25",
            Self::P50 => "_p50",
            Self::P75 => "_p75",
            Self::P90 => "_p90",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZarrMetric {
    pub group: ZarrGroup,
    pub array_name: String,
    pub variable: String,
    pub statistic: ZarrStatistic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZarrLeadWindow {
    pub start_h: u32,
    pub end_h: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZarrSelection {
    pub group: ZarrGroup,
    pub metrics: Vec<ZarrMetric>,
    pub window: ZarrLeadWindow,
}

impl ZarrSelection {
    /// Validate metric identity and a closed, one-based window against the selected run cap.
    pub fn validate(&self, max_lead_hours: u32) -> Result<(), ZarrValidationError> {
        Self::validate_fields(self.group, &self.metrics, self.window, max_lead_hours)
    }

    /// Validate borrowed selection fields without cloning the metric list.
    pub fn validate_fields(
        group: ZarrGroup,
        metrics: &[ZarrMetric],
        window: ZarrLeadWindow,
        max_lead_hours: u32,
    ) -> Result<(), ZarrValidationError> {
        validate_metrics(group, metrics)?;
        if window.start_h == 0 || window.start_h > window.end_h || window.end_h > max_lead_hours {
            return Err(ZarrValidationError::InvalidWindow {
                start_h: window.start_h,
                end_h: window.end_h,
                max_lead_hours,
            });
        }
        Ok(())
    }

    /// True when `derived` stays within the same group, chooses a non-empty subset of metrics,
    /// and selects a closed sub-window contained inside `self`.
    pub fn covers(&self, derived: &ZarrSelection) -> bool {
        self.group == derived.group
            && !derived.metrics.is_empty()
            && derived.window.start_h >= self.window.start_h
            && derived.window.end_h <= self.window.end_h
            && derived.window.start_h <= derived.window.end_h
            && derived
                .metrics
                .iter()
                .all(|metric| self.metrics.contains(metric))
    }
}

/// Opaque reference to an immutable, worker-registered batch selection.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunRef(pub String);

/// Identity of one concrete station, region, or frame read derived from a `RunRef`.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SelectionId(pub String);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ZarrResolvedRunRef {
    pub run_ref: RunRef,
    pub entry_id: String,
    pub selection: ZarrSelection,
    pub reference_time_utc: String,
    pub metadata_versions: Vec<ObjectVersion>,
    pub access_epoch: u64,
    pub worker_generation: u64,
}

impl ZarrResolvedRunRef {
    pub fn validate(&self, max_lead_hours: u32) -> Result<(), ZarrValidationError> {
        if self.run_ref.0.trim().is_empty() {
            return Err(ZarrValidationError::EmptyRunRef);
        }
        if self.entry_id.trim().is_empty() {
            return Err(ZarrValidationError::EmptyEntryId);
        }
        validate_utc("reference_time_utc", &self.reference_time_utc)?;
        self.selection.validate(max_lead_hours)?;
        validate_object_versions(&self.metadata_versions)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZarrAuthorizationState {
    NotLoggedIn,
    Authenticated,
    Expired,
    AccessDenied,
    IdentityUnverified,
    RemoteUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZarrChangeReason {
    AccountChanged,
    AccessRevoked,
    ObjectGenerationChanged,
    CacheCleared,
    WorkerRestarted,
    RequestReplaced,
}
/// Requested operation for the private decoded-block cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZarrCacheAction {
    Status,
    Configure,
    Clear,
}

/// Cache management request. Configuration values are required only for `configure`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ZarrCacheRequest {
    pub action: ZarrCacheAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_bytes: Option<u64>,
}

/// Logical and physical accounting for one authorized principal's cache.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ZarrCacheUsage {
    pub enabled: bool,
    pub capacity_bytes: u64,
    pub used_bytes: u64,
    pub disk_bytes: u64,
    pub cache_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    pub retention_allowed: bool,
}

impl ZarrCacheRequest {
    pub fn validate(&self) -> Result<(), ZarrValidationError> {
        match self.action {
            ZarrCacheAction::Status | ZarrCacheAction::Clear => {
                if self.enabled.is_some() || self.capacity_bytes.is_some() {
                    return Err(ZarrValidationError::UnexpectedCacheConfiguration);
                }
            }
            ZarrCacheAction::Configure => {
                if self.enabled.is_none() || self.capacity_bytes.is_none() {
                    return Err(ZarrValidationError::MissingCacheConfiguration);
                }
                if self.enabled == Some(true) && self.capacity_bytes == Some(0) {
                    return Err(ZarrValidationError::ZeroEnabledCacheCapacity);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObjectVersion {
    pub bucket: String,
    pub key: String,
    /// GCS generations are kept as decimal strings to avoid JSON number precision loss.
    pub generation: String,
    pub size: u64,
}

impl ObjectVersion {
    pub fn validate(&self) -> Result<(), ZarrValidationError> {
        if self.bucket.trim().is_empty() || self.key.trim().is_empty() {
            return Err(ZarrValidationError::EmptyObjectIdentity);
        }
        if self.generation.is_empty() || !self.generation.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(ZarrValidationError::InvalidGeneration {
                key: self.key.clone(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VersionManifest {
    /// Lowercase SHA-256 over the canonical, sorted source identity.
    pub manifest_id: String,
    pub group: ZarrGroup,
    pub reference_time_utc: String,
    pub metrics: Vec<ZarrMetric>,
    pub objects: Vec<ObjectVersion>,
    /// Verification time is recorded but excluded from `manifest_id`.
    pub checked_at_utc: String,
}

impl VersionManifest {
    pub fn validate(&self) -> Result<(), ZarrValidationError> {
        if self.manifest_id.len() != 64
            || !self
                .manifest_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ZarrValidationError::InvalidManifestId);
        }
        validate_utc("reference_time_utc", &self.reference_time_utc)?;
        validate_utc("checked_at_utc", &self.checked_at_utc)?;
        validate_metrics(self.group, &self.metrics)?;
        validate_object_versions(&self.objects)
    }
}

/// Fixed-size, bounded counters for one worker request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ZarrRequestStats {
    pub index_bytes: u64,
    pub payload_bytes: u64,
    pub metadata_bytes: u64,
    pub validation_bytes: u64,
    /// Subset of `payload_bytes`; do not add it to the total again.
    pub extra_bytes: u64,
    pub attempts: u32,
    pub retries: u32,
    pub unique_blocks: u32,
    pub reused_blocks: u32,
    pub elapsed_ms: u64,
}

impl ZarrRequestStats {
    pub fn validate(&self) -> Result<(), ZarrValidationError> {
        if self.retries > self.attempts || self.extra_bytes > self.payload_bytes {
            return Err(ZarrValidationError::InvalidRequestStats);
        }
        self.index_bytes
            .checked_add(self.payload_bytes)
            .and_then(|total| total.checked_add(self.metadata_bytes))
            .and_then(|total| total.checked_add(self.validation_bytes))
            .ok_or(ZarrValidationError::RequestStatsOverflow)?;
        Ok(())
    }

    /// Total transferred bytes. `extra_bytes` is already part of `payload_bytes`.
    pub fn total_bytes(&self) -> Result<u64, ZarrValidationError> {
        self.validate()?;
        self.index_bytes
            .checked_add(self.payload_bytes)
            .and_then(|total| total.checked_add(self.metadata_bytes))
            .and_then(|total| total.checked_add(self.validation_bytes))
            .ok_or(ZarrValidationError::RequestStatsOverflow)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum ZarrValidationError {
    #[error("at least one Zarr metric is required")]
    EmptyMetrics,
    #[error("Zarr metric identifiers must not be empty")]
    EmptyMetricIdentifier,
    #[error("Zarr array `{array_name}` does not match `{variable}` and its statistic")]
    InvalidMetricMapping {
        array_name: String,
        variable: String,
    },
    #[error("Zarr metric `{array_name}` does not belong to group `{group}`")]
    MixedGroups { array_name: String, group: String },
    #[error("duplicate Zarr metric `{0}`")]
    DuplicateMetric(String),
    #[error("invalid closed lead-time window {start_h}–{end_h} h for run cap {max_lead_hours} h")]
    InvalidWindow {
        start_h: u32,
        end_h: u32,
        max_lead_hours: u32,
    },
    #[error("`{field}` must be a canonical UTC timestamp ending in Z")]
    InvalidUtc { field: &'static str },
    #[error("run_ref must not be empty")]
    EmptyRunRef,
    #[error("entry_id must not be empty")]
    EmptyEntryId,
    #[error("object bucket and key must not be empty")]
    EmptyObjectIdentity,
    #[error("object `{key}` has a non-decimal generation")]
    InvalidGeneration { key: String },
    #[error("duplicate object key `{key}`")]
    DuplicateObjectKey { key: String },
    #[error("a version manifest requires at least one object")]
    EmptyObjectVersions,
    #[error("manifest_id must be a 64-character lowercase SHA-256 digest")]
    InvalidManifestId,
    #[error("request counters violate retry, byte-subset, or overflow invariants")]
    InvalidRequestStats,
    #[error("request byte counters overflow u64")]
    RequestStatsOverflow,
    #[error("cache status and clear actions must not include configuration")]
    UnexpectedCacheConfiguration,
    #[error("cache configure action requires enabled and capacity_bytes")]
    MissingCacheConfiguration,
    #[error("enabled cache capacity must be greater than zero")]
    ZeroEnabledCacheCapacity,
}

fn validate_metrics(group: ZarrGroup, metrics: &[ZarrMetric]) -> Result<(), ZarrValidationError> {
    if metrics.is_empty() {
        return Err(ZarrValidationError::EmptyMetrics);
    }
    let mut arrays = BTreeSet::new();
    let mut metric_pairs = BTreeSet::new();
    for metric in metrics {
        if metric.array_name.trim().is_empty() || metric.variable.trim().is_empty() {
            return Err(ZarrValidationError::EmptyMetricIdentifier);
        }
        let suffix = metric.statistic.suffix();
        if metric.variable.trim() != metric.variable
            || metric.variable.contains('/')
            || metric.variable.bytes().any(|byte| byte.is_ascii_control())
            || metric.array_name.strip_suffix(suffix) != Some(metric.variable.as_str())
        {
            return Err(ZarrValidationError::InvalidMetricMapping {
                array_name: metric.array_name.clone(),
                variable: metric.variable.clone(),
            });
        }
        if metric.group != group {
            return Err(ZarrValidationError::MixedGroups {
                array_name: metric.array_name.clone(),
                group: group.as_str().to_owned(),
            });
        }
        if !arrays.insert(metric.array_name.as_str())
            || !metric_pairs.insert((metric.variable.as_str(), metric.statistic))
        {
            return Err(ZarrValidationError::DuplicateMetric(
                metric.array_name.clone(),
            ));
        }
    }
    Ok(())
}

fn validate_object_versions(objects: &[ObjectVersion]) -> Result<(), ZarrValidationError> {
    if objects.is_empty() {
        return Err(ZarrValidationError::EmptyObjectVersions);
    }
    let mut keys = BTreeSet::new();
    for object in objects {
        object.validate()?;
        if !keys.insert((object.bucket.as_str(), object.key.as_str())) {
            return Err(ZarrValidationError::DuplicateObjectKey {
                key: object.key.clone(),
            });
        }
    }
    Ok(())
}

fn validate_utc(field: &'static str, value: &str) -> Result<(), ZarrValidationError> {
    let valid = value.ends_with('Z')
        && parse_utc_rfc3339(value).is_some_and(|timestamp| format_utc_rfc3339(timestamp) == value);
    if valid {
        Ok(())
    } else {
        Err(ZarrValidationError::InvalidUtc { field })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ObjectVersion, VersionManifest, ZarrGroup, ZarrLeadWindow, ZarrMetric, ZarrRequestStats,
        ZarrSelection, ZarrStatistic, ZarrValidationError,
    };

    fn metric(
        group: ZarrGroup,
        array: &str,
        variable: &str,
        statistic: ZarrStatistic,
    ) -> ZarrMetric {
        ZarrMetric {
            group,
            array_name: array.to_owned(),
            variable: variable.to_owned(),
            statistic,
        }
    }

    fn object(generation: &str) -> ObjectVersion {
        ObjectVersion {
            bucket: "weathernext_3_0_0_statistics".to_owned(),
            key: "zarr/predictions.zarr/res_0p1/chunk".to_owned(),
            generation: generation.to_owned(),
            size: 1024,
        }
    }

    fn valid_manifest() -> VersionManifest {
        VersionManifest {
            manifest_id: "a".repeat(64),
            group: ZarrGroup::Res0p1,
            reference_time_utc: "2026-12-22T00:00:00Z".to_owned(),
            metrics: vec![metric(
                ZarrGroup::Res0p1,
                "temperature_2m_mean",
                "temperature_2m",
                ZarrStatistic::Mean,
            )],
            objects: vec![object("18446744073709551616")],
            checked_at_utc: "2026-12-22T00:01:00Z".to_owned(),
        }
    }

    #[test]
    fn zarr_selection_enforces_group_uniqueness_and_closed_windows() {
        let valid = ZarrSelection {
            group: ZarrGroup::Res0p1,
            metrics: vec![metric(
                ZarrGroup::Res0p1,
                "temperature_2m_mean",
                "temperature_2m",
                ZarrStatistic::Mean,
            )],
            window: ZarrLeadWindow {
                start_h: 1,
                end_h: 48,
            },
        };
        assert_eq!(valid.validate(48), Ok(()));

        let mut duplicate = valid.clone();
        duplicate.metrics.push(duplicate.metrics[0].clone());
        assert!(matches!(
            duplicate.validate(48),
            Err(ZarrValidationError::DuplicateMetric(_))
        ));

        let mut mixed = valid.clone();
        mixed.metrics.push(metric(
            ZarrGroup::Res0p05,
            "temperature_2m_p10",
            "temperature_2m",
            ZarrStatistic::P10,
        ));
        assert!(matches!(
            mixed.validate(48),
            Err(ZarrValidationError::MixedGroups { .. })
        ));

        for window in [
            ZarrLeadWindow {
                start_h: 0,
                end_h: 1,
            },
            ZarrLeadWindow {
                start_h: 5,
                end_h: 4,
            },
            ZarrLeadWindow {
                start_h: 1,
                end_h: 49,
            },
        ] {
            let invalid = ZarrSelection {
                window,
                ..valid.clone()
            };
            assert!(matches!(
                invalid.validate(48),
                Err(ZarrValidationError::InvalidWindow { .. })
            ));
        }
    }

    #[test]
    fn zarr_manifest_requires_canonical_utc_and_decimal_generations() {
        let mut manifest = valid_manifest();
        assert!(manifest.validate().is_ok());
        assert_eq!(
            serde_json::to_string(&ZarrGroup::Res0p1).unwrap(),
            "\"res_0p1\""
        );

        manifest.reference_time_utc = "2026-12-22T00:00:00+00:00".to_owned();
        assert!(matches!(
            manifest.validate(),
            Err(ZarrValidationError::InvalidUtc { .. })
        ));

        manifest = valid_manifest();
        manifest.checked_at_utc = "2026-02-31T00:00:00Z".to_owned();
        assert!(matches!(
            manifest.validate(),
            Err(ZarrValidationError::InvalidUtc { .. })
        ));

        manifest = valid_manifest();
        manifest.objects[0] = object("18446744073709551616x");
        assert!(matches!(
            manifest.validate(),
            Err(ZarrValidationError::InvalidGeneration { .. })
        ));
    }

    #[test]
    fn zarr_cache_actions_require_configuration_only_when_configuring() {
        use super::{ZarrCacheAction, ZarrCacheRequest};

        let status = ZarrCacheRequest {
            action: ZarrCacheAction::Status,
            enabled: None,
            capacity_bytes: None,
        };
        assert!(status.validate().is_ok());
        let clear = ZarrCacheRequest {
            action: ZarrCacheAction::Clear,
            ..status.clone()
        };
        assert!(clear.validate().is_ok());

        let configure = ZarrCacheRequest {
            action: ZarrCacheAction::Configure,
            enabled: Some(false),
            capacity_bytes: Some(0),
        };
        assert!(configure.validate().is_ok());
        assert!(
            ZarrCacheRequest {
                enabled: None,
                ..configure.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            ZarrCacheRequest {
                capacity_bytes: None,
                ..configure.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            ZarrCacheRequest {
                enabled: Some(true),
                capacity_bytes: Some(0),
                ..configure
            }
            .validate()
            .is_err()
        );
        assert!(
            ZarrCacheRequest {
                action: ZarrCacheAction::Status,
                enabled: Some(true),
                ..status
            }
            .validate()
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(ZarrCacheAction::Clear).unwrap(),
            serde_json::json!("clear")
        );
    }

    #[test]
    fn zarr_request_statistics_enforce_subset_retry_and_overflow_invariants() {
        let valid = ZarrRequestStats {
            index_bytes: 12,
            payload_bytes: 80,
            metadata_bytes: 4,
            validation_bytes: 2,
            extra_bytes: 8,
            attempts: 3,
            retries: 2,
            unique_blocks: 1,
            reused_blocks: 2,
            elapsed_ms: 50,
        };
        assert_eq!(valid.total_bytes(), Ok(98));

        let invalid = ZarrRequestStats {
            extra_bytes: 81,
            ..valid
        };
        assert_eq!(
            invalid.validate(),
            Err(ZarrValidationError::InvalidRequestStats)
        );

        let overflow = ZarrRequestStats {
            index_bytes: u64::MAX,
            payload_bytes: 1,
            ..ZarrRequestStats::default()
        };
        assert_eq!(
            overflow.validate(),
            Err(ZarrValidationError::RequestStatsOverflow)
        );
    }
}
